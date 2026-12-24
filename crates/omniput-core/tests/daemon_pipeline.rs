use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::net::{SocketAddr, UdpSocket};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use omniput_backend::{
    CannotInjectReason, CaptureBackend, CaptureSession, ControlledState, Edge, EdgeHit,
    EdgeMonitor, EmitAlert, EmitAlertSink, EmitBackend, EnvironmentReaderWaker, GrabGuard,
    GrabRelease, HyprlandDevicePointer, HyprlandPointerSettings, IdleEvent, OsPointerSettings,
    PointerEnvironment, PointerEnvironmentReader, PointerMeasureTap, ReleaseCursorHint,
    ScreenOutput, StaticPointerEnvironmentReader, WindowsPointerSettings,
};
use omniput_config::{MANAGED_STATE_HEADER, parse_managed_state};
use omniput_core::daemon::{DaemonLogger, RECONNECT_MAX_DELAY};
use omniput_core::{CoreDaemon, DaemonConfig};
use omniput_ipc::{IpcClient, IpcEndpoint, IpcSubscription};
use omniput_net::{ManualClock, NetConfig, NetEdge, NetEvent, NetNode, TimingConfig, TrustStore};
use omniput_proto::ipc_wire::ipc::{
    AccelVerdict, AcceptPairingRequest, ConfigLoadState, ConfigValueSource, FocusChangeReason,
    FocusKind, FocusReturnReason, GetStatusRequest, GoPeerRequest, LayoutRelation, RegisterModuleRequest,
    RemovePeerRequest, RespondPairingRequest, SetLayoutRequest, StartPairingRequest,
    client_message, daemon_response, ipc_event,
};
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};
use thiserror::Error;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let s = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omniput-core-test-{tag}-{}-{s}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Error)]
#[error("{0}")]
struct FakeError(String);

impl omniput_backend::BackendError for FakeError {
    fn classify(&self) -> omniput_backend::ErrorClass {
        if self.0.starts_with("fatal:") {
            omniput_backend::ErrorClass::Fatal
        } else {
            omniput_backend::ErrorClass::Transient
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PlacementRecord {
    edge: Edge,
    position: f64,
    x: i32,
    y: i32,
    is_release: bool,
    centered: bool,
}

struct FakeScreen {
    width: i32,
    height: i32,
    cooldown: Duration,
    cursor: Mutex<(i32, i32)>,
    placements: Mutex<Vec<PlacementRecord>>,
    active_edge: Mutex<Option<Edge>>,
    retrigger_guard: Mutex<Option<(Option<Edge>, Instant, bool)>>,
}

impl FakeScreen {
    fn new(width: i32, height: i32) -> Arc<Self> {
        Arc::new(Self {
            width,
            height,
            cooldown: Duration::from_millis(120),
            cursor: Mutex::new((width / 2, height / 2)),
            placements: Mutex::new(Vec::new()),
            active_edge: Mutex::new(None),
            retrigger_guard: Mutex::new(None),
        })
    }

    fn cursor(&self) -> (i32, i32) {
        *self.cursor.lock().unwrap()
    }

    fn wait_placement_count(&self, min_count: usize, timeout: Duration) -> PlacementRecord {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let list = self.placements.lock().unwrap();
                if list.len() >= min_count {
                    return *list.last().unwrap();
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for placement count >= {min_count}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn edge_point(&self, edge: Edge, position: f64, nudge: i32) -> (i32, i32) {
        let pos = if position.is_finite() {
            position.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let px_x = (pos * f64::from((self.width - 1).max(0))).round() as i32;
        let px_y = (pos * f64::from((self.height - 1).max(0))).round() as i32;
        match edge {
            Edge::Left => (nudge.min(self.width - 1), px_y),
            Edge::Right => ((self.width - 1 - nudge).max(0), px_y),
            Edge::Top => (px_x, nudge.min(self.height - 1)),
            Edge::Bottom => (px_x, (self.height - 1 - nudge).max(0)),
        }
    }

    fn arm_guard(&self, edge: Option<Edge>, latched: bool) {
        *self.active_edge.lock().unwrap() = None;
        *self.retrigger_guard.lock().unwrap() =
            Some((edge, Instant::now() + self.cooldown, latched));
    }

    fn place_on_edge(&self, edge: Edge) {
        *self.active_edge.lock().unwrap() = Some(edge);
        *self.retrigger_guard.lock().unwrap() =
            Some((Some(edge), Instant::now() + self.cooldown, true));
    }

    fn wait_retrigger_cooldown(&self) {
        loop {
            let dl = {
                let guard = self.retrigger_guard.lock().unwrap();
                match *guard {
                    Some((_, dl, _)) => dl,
                    None => return,
                }
            };
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return;
            }
            thread::sleep(rem);
        }
    }

    fn eval_cursor_move(&self, x: i32, y: i32, cap: &FakeCaptureState) {
        let now = Instant::now();
        let monitored = cap.monitored_edges.lock().unwrap().clone();
        let candidate = [
            (Edge::Left, x <= 0),
            (Edge::Right, x >= self.width - 1),
            (Edge::Top, y <= 0),
            (Edge::Bottom, y >= self.height - 1),
        ]
        .into_iter()
        .find(|&(e, touching)| touching && monitored.contains(&e))
        .map(|(e, _)| e);

        let mut active = self.active_edge.lock().unwrap();
        let mut guard = self.retrigger_guard.lock().unwrap();
        if let Some(prev) = *active {
            if candidate == Some(prev) {
                return;
            }
            *active = None;
            if let Some((target, dl, latched)) = guard.as_mut()
                && target.is_none_or(|t| t == prev)
            {
                *latched = false;
                if now >= *dl {
                    *guard = None;
                }
            }
        }

        let Some(edge) = candidate else {
            return;
        };
        *active = Some(edge);

        if let Some((target, dl, latched)) = guard.as_mut()
            && target.is_none_or(|t| t == edge)
        {
            if *latched || now < *dl {
                *latched = true;
                return;
            }
            *guard = None;
        }

        let pos = match edge {
            Edge::Left | Edge::Right => f64::from(y) / f64::from((self.height - 1).max(1)),
            Edge::Top | Edge::Bottom => f64::from(x) / f64::from((self.width - 1).max(1)),
        };
        cap.push_idle(IdleEvent::EdgeHit(EdgeHit {
            edge,
            position: pos,
            output_id: 1,
        }));
    }
}

struct FakeCaptureState {
    idle_queue: Mutex<VecDeque<IdleEvent>>,
    raw_queue: Mutex<VecDeque<Event>>,
    idle_errors: Mutex<VecDeque<FakeError>>,
    raw_errors: Mutex<VecDeque<FakeError>>,
    idle_calls: AtomicUsize,
    wake: Condvar,
    grabbed: AtomicBool,
    controlled: AtomicBool,
    grab_count: AtomicUsize,
    release_count: AtomicUsize,
    clear_edge_hit_calls: AtomicUsize,
    grab_blocked: AtomicBool,
    grab_entered: AtomicUsize,
    monitored_edges: Mutex<Vec<Edge>>,
    local_remap_keys: Mutex<Vec<KeyCode>>,
}

impl FakeCaptureState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            idle_queue: Mutex::new(VecDeque::new()),
            raw_queue: Mutex::new(VecDeque::new()),
            idle_errors: Mutex::new(VecDeque::new()),
            raw_errors: Mutex::new(VecDeque::new()),
            idle_calls: AtomicUsize::new(0),
            wake: Condvar::new(),
            grabbed: AtomicBool::new(false),
            controlled: AtomicBool::new(false),
            grab_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            clear_edge_hit_calls: AtomicUsize::new(0),
            grab_blocked: AtomicBool::new(false),
            grab_entered: AtomicUsize::new(0),
            monitored_edges: Mutex::new(Vec::new()),
            local_remap_keys: Mutex::new(Vec::new()),
        })
    }

    #[track_caller]
    fn wait_local_remap_keys(&self, expected: &[KeyCode], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let current = self.local_remap_keys.lock().unwrap().clone();
            if current == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for local_remap_keys={expected:?}, current={current:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn push_idle(&self, ev: IdleEvent) {
        self.idle_queue.lock().unwrap().push_back(ev);
        self.wake.notify_all();
    }

    fn push_raw(&self, ev: Event) {
        self.raw_queue.lock().unwrap().push_back(ev);
        self.wake.notify_all();
    }

    fn push_idle_error(&self, err: FakeError) {
        self.idle_errors.lock().unwrap().push_back(err);
        self.wake.notify_all();
    }

    fn push_raw_error(&self, err: FakeError) {
        self.raw_errors.lock().unwrap().push_back(err);
        self.wake.notify_all();
    }

    fn is_grabbed(&self) -> bool {
        self.grabbed.load(Ordering::Acquire)
    }

    fn is_controlled(&self) -> bool {
        self.controlled.load(Ordering::Acquire)
    }

    #[track_caller]
    fn wait_grabbed(&self, expected: bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.is_grabbed() != expected {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grabbed={expected}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[track_caller]
    fn wait_controlled(&self, expected: bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.is_controlled() != expected {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for controlled={expected}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[track_caller]
    fn wait_monitored_edge(&self, edge: Edge, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.monitored_edges.lock().unwrap().contains(&edge) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for monitored edge {edge:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct FakeCaptureBackend {
    shared: Arc<FakeCaptureState>,
    screen: Arc<FakeScreen>,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

struct FakeCaptureSession {
    shared: Arc<FakeCaptureState>,
    screen: Arc<FakeScreen>,
    release_hint: Option<ReleaseCursorHint>,
    released: bool,
}

impl GrabRelease for FakeCaptureSession {
    fn release(&mut self) {
        if !self.released {
            self.released = true;
            match self.release_hint.take() {
                Some(ReleaseCursorHint::Edge { edge, position }) => {
                    let (nx, ny) = self.screen.edge_point(edge, position, 8);
                    *self.screen.cursor.lock().unwrap() = (nx, ny);
                    self.screen
                        .placements
                        .lock()
                        .unwrap()
                        .push(PlacementRecord {
                            edge,
                            position,
                            x: nx,
                            y: ny,
                            is_release: true,
                            centered: false,
                        });
                    self.screen.arm_guard(Some(edge), false);
                }
                Some(ReleaseCursorHint::Center) => {
                    let (cx, cy) = (self.screen.width / 2, self.screen.height / 2);
                    *self.screen.cursor.lock().unwrap() = (cx, cy);
                    self.screen
                        .placements
                        .lock()
                        .unwrap()
                        .push(PlacementRecord {
                            edge: Edge::Left,
                            position: 0.5,
                            x: cx,
                            y: cy,
                            is_release: true,
                            centered: true,
                        });
                    self.screen.arm_guard(None, false);
                }
                None => {}
            }
            self.shared.grabbed.store(false, Ordering::Release);
            self.shared.release_count.fetch_add(1, Ordering::AcqRel);
            self.shared.wake.notify_all();
        }
    }
}

impl CaptureSession for FakeCaptureSession {
    type Error = FakeError;

    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        let deadline = timeout.map(|d| Instant::now() + d);
        loop {
            if self
                .shared
                .idle_queue
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, IdleEvent::EndSession))
            {
                self.release_hint = Some(ReleaseCursorHint::Center);
                return Ok(ControlFlow::Break(()));
            }
            let mut q = self.shared.raw_queue.lock().unwrap();
            if let Some(err) = self.shared.raw_errors.lock().unwrap().pop_front() {
                return Err(err);
            }
            while let Some(ev) = q.pop_front() {
                drop(q);
                if on_raw(ev).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                q = self.shared.raw_queue.lock().unwrap();
            }
            if let Some(err) = self.shared.raw_errors.lock().unwrap().pop_front() {
                return Err(err);
            }
            match deadline {
                None => {
                    let guard = self.shared.wake.wait(q).unwrap();
                    drop(guard);
                }
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let (guard, _) = self.shared.wake.wait_timeout(q, rem).unwrap();
                    drop(guard);
                }
            }
        }
    }

    fn set_release_cursor_hint(&mut self, hint: ReleaseCursorHint) {
        self.release_hint = Some(hint);
    }
}

impl CaptureBackend for FakeCaptureBackend {
    type Error = FakeError;
    type Session<'a>
        = FakeCaptureSession
    where
        Self: 'a;

    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
        self.shared.grab_entered.fetch_add(1, Ordering::AcqRel);
        if self.shared.grab_blocked.load(Ordering::Acquire) {
            let mut q = self.shared.raw_queue.lock().unwrap();
            while self.shared.grab_blocked.load(Ordering::Acquire) {
                q = self.shared.wake.wait(q).unwrap();
            }
        }
        self.shared.raw_queue.lock().unwrap().clear();
        self.shared.grabbed.store(true, Ordering::Release);
        self.shared.grab_count.fetch_add(1, Ordering::AcqRel);
        Ok(GrabGuard::new(FakeCaptureSession {
            shared: Arc::clone(&self.shared),
            screen: Arc::clone(&self.screen),
            release_hint: None,
            released: false,
        }))
    }

    fn clear_pending_edge_hit(&mut self) {
        self.shared
            .clear_edge_hit_calls
            .fetch_add(1, Ordering::AcqRel);
    }
}

impl EdgeMonitor for FakeCaptureBackend {
    type Error = FakeError;

    fn set_monitored_edges(&mut self, edges: &[Edge]) -> Result<(), Self::Error> {
        *self.shared.monitored_edges.lock().unwrap() = edges.to_vec();
        Ok(())
    }

    fn set_local_remap_keys(&mut self, keys: &[KeyCode]) -> Result<(), Self::Error> {
        *self.shared.local_remap_keys.lock().unwrap() = keys.to_vec();
        Ok(())
    }

    fn set_controlled_mode(&mut self, state: ControlledState) -> Result<(), Self::Error> {
        match state {
            ControlledState::Controlled { entry_edge } => {
                self.shared.controlled.store(true, Ordering::Release);
                self.shared
                    .idle_queue
                    .lock()
                    .unwrap()
                    .retain(|ev| !matches!(ev, IdleEvent::EdgeHit(_)));
                self.screen.arm_guard(entry_edge, false);
            }
            ControlledState::Local => {
                self.shared.controlled.store(false, Ordering::Release);
                self.shared
                    .idle_queue
                    .lock()
                    .unwrap()
                    .retain(|ev| !matches!(ev, IdleEvent::EdgeHit(_) | IdleEvent::CannotInject(_)));
                let cur_edge = *self.screen.active_edge.lock().unwrap();
                if let Some(edge) = cur_edge {
                    self.screen.arm_guard(Some(edge), true);
                }
            }
        }
        Ok(())
    }

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.dispatch_idle(timeout, &mut |ev| match ev {
            IdleEvent::EdgeHit(hit) => on_hit(hit),
            IdleEvent::Key(_)
            | IdleEvent::LocalRemapKey { .. }
            | IdleEvent::CannotInject(_)
            | IdleEvent::PowerSuspend
            | IdleEvent::PowerResume
            | IdleEvent::EndSession => ControlFlow::Continue(()),
        })
    }

    fn dispatch_idle(
        &mut self,
        timeout: Option<Duration>,
        on_event: &mut dyn FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.shared.idle_calls.fetch_add(1, Ordering::AcqRel);
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut q = self.shared.idle_queue.lock().unwrap();
        loop {
            if let Some(err) = self.shared.idle_errors.lock().unwrap().pop_front() {
                return Err(err);
            }
            while let Some(ev) = q.pop_front() {
                drop(q);
                if on_event(ev).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                q = self.shared.idle_queue.lock().unwrap();
            }
            if let Some(err) = self.shared.idle_errors.lock().unwrap().pop_front() {
                return Err(err);
            }
            match deadline {
                None => q = self.shared.wake.wait(q).unwrap(),
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let (guard, _) = self.shared.wake.wait_timeout(q, rem).unwrap();
                    q = guard;
                }
            }
        }
    }
}

type MotionCurveFn = Box<dyn Fn(i32, i32, Duration) -> (i32, i32) + Send + Sync>;

struct FakeEmitState {
    emitted: Mutex<Vec<Event>>,
    release_all_count: AtomicUsize,
    fail_next: AtomicBool,
    next_fatal: AtomicBool,
    controlled: AtomicBool,
    alert_sink: Mutex<Option<EmitAlertSink>>,
    wake: Condvar,
    accel_curve: Option<MotionCurveFn>,
}

impl FakeEmitState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            emitted: Mutex::new(Vec::new()),
            release_all_count: AtomicUsize::new(0),
            fail_next: AtomicBool::new(false),
            next_fatal: AtomicBool::new(false),
            controlled: AtomicBool::new(false),
            alert_sink: Mutex::new(None),
            wake: Condvar::new(),
            accel_curve: None,
        })
    }

    fn with_curve(curve: Option<MotionCurveFn>) -> Arc<Self> {
        Arc::new(Self {
            emitted: Mutex::new(Vec::new()),
            release_all_count: AtomicUsize::new(0),
            fail_next: AtomicBool::new(false),
            next_fatal: AtomicBool::new(false),
            controlled: AtomicBool::new(false),
            alert_sink: Mutex::new(None),
            wake: Condvar::new(),
            accel_curve: curve,
        })
    }

    fn clear_events(&self) {
        self.emitted.lock().unwrap().clear();
    }

    fn push_alert(&self, alert: EmitAlert) {
        if let Some(sink) = self.alert_sink.lock().unwrap().as_ref() {
            sink(alert);
        }
    }

    fn wait_for_event(&self, pred: impl Fn(&Event) -> bool, timeout: Duration) -> Event {
        self.wait_for_event_since(0, pred, timeout)
    }

    fn wait_for_event_since(
        &self,
        start: usize,
        pred: impl Fn(&Event) -> bool,
        timeout: Duration,
    ) -> Event {
        let deadline = Instant::now() + timeout;
        let mut list = self.emitted.lock().unwrap();
        loop {
            if let Some(ev) = list[start..].iter().find(|e| pred(e)).copied() {
                return ev;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for fake emit event");
            let (guard, _) = self.wake.wait_timeout(list, rem).unwrap();
            list = guard;
        }
    }

    fn wait_release_all_at_least(&self, min_count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.release_all_count.load(Ordering::Acquire) < min_count {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for release_all >= {min_count} (got {})",
                self.release_all_count.load(Ordering::Acquire)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

struct FakeEmitBackend {
    shared: Arc<FakeEmitState>,
    cap: Arc<FakeCaptureState>,
    screen: Arc<FakeScreen>,
    measure_tap: Option<Arc<PointerMeasureTap>>,
    last_motion_at: Option<Instant>,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

impl EmitBackend for FakeEmitBackend {
    type Error = FakeError;

    fn place_cursor(&mut self, edge: Edge, position: f64) -> Result<(), Self::Error> {
        let (x, y) = self.screen.edge_point(edge, position, 0);
        *self.screen.cursor.lock().unwrap() = (x, y);
        self.screen
            .placements
            .lock()
            .unwrap()
            .push(PlacementRecord {
                edge,
                position,
                x,
                y,
                is_release: false,
                centered: false,
            });
        if !self.cap.is_grabbed() {
            self.screen.place_on_edge(edge);
        }
        if let Some(tap) = &self.measure_tap
            && tap.is_active()
        {
            tap.push_emit_anchor(x, y);
        }
        self.shared.wake.notify_all();
        Ok(())
    }

    fn center_cursor(&mut self) -> Result<(), Self::Error> {
        let (x, y) = (self.screen.width / 2, self.screen.height / 2);
        *self.screen.cursor.lock().unwrap() = (x, y);
        self.screen
            .placements
            .lock()
            .unwrap()
            .push(PlacementRecord {
                edge: Edge::Left,
                position: 0.5,
                x,
                y,
                is_release: false,
                centered: true,
            });
        if let Some(tap) = &self.measure_tap
            && tap.is_active()
        {
            tap.push_emit_anchor(x, y);
        }
        self.shared.wake.notify_all();
        Ok(())
    }

    fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
        if self.shared.next_fatal.swap(false, Ordering::AcqRel) {
            return Err(FakeError("fatal: simulated fatal emit failure".to_string()));
        }
        if self.shared.fail_next.swap(false, Ordering::AcqRel) {
            return Err(FakeError("simulated SendInput UIPI block".to_string()));
        }
        if let Event::PointerMotion { dx, dy } = event {
            let now = Instant::now();
            let dt = self
                .last_motion_at
                .map_or(Duration::from_millis(8), |prev| {
                    now.saturating_duration_since(prev)
                })
                .max(Duration::from_millis(1));
            self.last_motion_at = Some(now);
            let (pdx, pdy) = match &self.shared.accel_curve {
                Some(curve) => curve(dx, dy, dt),
                None => (dx, dy),
            };
            let (nx, ny) = {
                let mut cur = self.screen.cursor.lock().unwrap();
                cur.0 = (cur.0 + pdx).clamp(0, self.screen.width - 1);
                cur.1 = (cur.1 + pdy).clamp(0, self.screen.height - 1);
                *cur
            };
            if let Some(tap) = &self.measure_tap
                && tap.is_active()
            {
                tap.push_position(nx, ny);
            }
            if !self.cap.is_grabbed()
                && self.shared.controlled.load(Ordering::Acquire)
                && self.cap.is_controlled()
            {
                self.screen.eval_cursor_move(nx, ny, &self.cap);
            }
        }
        self.shared.emitted.lock().unwrap().push(event);
        self.shared.wake.notify_all();
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), Self::Error> {
        self.shared.release_all_count.fetch_add(1, Ordering::AcqRel);
        self.shared.wake.notify_all();
        Ok(())
    }

    fn set_pointer_measure_tap(&mut self, tap: Option<Arc<PointerMeasureTap>>) {
        self.measure_tap = tap;
    }

    fn set_pointer_measuring(&mut self, active: bool) {
        if active && let Some(tap) = &self.measure_tap {
            let (x, y) = self.screen.cursor();
            tap.push_emit_anchor(x, y);
        }
    }

    fn set_alert_sink(&mut self, sink: Option<EmitAlertSink>) {
        *self.shared.alert_sink.lock().unwrap() = sink;
    }

    fn set_controlled_mode(&mut self, controlled: bool) {
        self.shared.controlled.store(controlled, Ordering::Release);
    }
}

struct FakeEnvWakeInner {
    stopped: AtomicBool,
    rev: Mutex<u64>,
    cv: Condvar,
}

#[derive(Clone)]
struct FakeEnvWaker(Arc<FakeEnvWakeInner>);

impl EnvironmentReaderWaker for FakeEnvWaker {
    fn wake(&self) {
        self.0.stopped.store(true, Ordering::Release);
        let mut g = self.0.rev.lock().unwrap();
        *g = g.wrapping_add(1);
        self.0.cv.notify_all();
    }
}

struct FakeEnvState {
    env: Mutex<PointerEnvironment>,
    read_block_until_released: AtomicBool,
    read_entered: AtomicBool,
    wake: Arc<FakeEnvWakeInner>,
}

impl FakeEnvState {
    fn new(env: PointerEnvironment, block_reads: bool) -> Arc<Self> {
        Arc::new(Self {
            env: Mutex::new(env),
            read_block_until_released: AtomicBool::new(block_reads),
            read_entered: AtomicBool::new(false),
            wake: Arc::new(FakeEnvWakeInner {
                stopped: AtomicBool::new(false),
                rev: Mutex::new(0),
                cv: Condvar::new(),
            }),
        })
    }

    fn release_reads_with_env(&self, env: PointerEnvironment) {
        *self.env.lock().unwrap() = env;
        self.read_block_until_released
            .store(false, Ordering::Release);
        let mut g = self.wake.rev.lock().unwrap();
        *g = g.wrapping_add(1);
        self.wake.cv.notify_all();
    }

    fn push_env(&self, env: PointerEnvironment) {
        *self.env.lock().unwrap() = env;
        let mut g = self.wake.rev.lock().unwrap();
        *g = g.wrapping_add(1);
        self.wake.cv.notify_all();
    }
}

struct FakePointerEnvironmentReader {
    shared: Arc<FakeEnvState>,
    last_seen_rev: u64,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

impl PointerEnvironmentReader for FakePointerEnvironmentReader {
    type Error = FakeError;
    type Waker = FakeEnvWaker;

    fn waker(&self) -> Self::Waker {
        FakeEnvWaker(Arc::clone(&self.shared.wake))
    }

    fn read_environment(&mut self) -> PointerEnvironment {
        self.shared.read_entered.store(true, Ordering::Release);
        let mut g = self.shared.wake.rev.lock().unwrap();
        while self
            .shared
            .read_block_until_released
            .load(Ordering::Acquire)
            && !self.shared.wake.stopped.load(Ordering::Acquire)
        {
            let (next, _) = self
                .shared
                .wake
                .cv
                .wait_timeout(g, Duration::from_secs(5))
                .unwrap();
            g = next;
        }
        self.last_seen_rev = *g;
        self.shared.env.lock().unwrap().clone()
    }

    fn wait_for_change(&mut self) -> Result<ControlFlow<()>, Self::Error> {
        let mut g = self.shared.wake.rev.lock().unwrap();
        while *g == self.last_seen_rev && !self.shared.wake.stopped.load(Ordering::Acquire) {
            g = self.shared.wake.cv.wait(g).unwrap();
        }
        if self.shared.wake.stopped.load(Ordering::Acquire) {
            Ok(ControlFlow::Break(()))
        } else {
            Ok(ControlFlow::Continue(()))
        }
    }
}

fn fast_timing() -> TimingConfig {
    TimingConfig {
        handshake_retransmit_interval: Duration::from_millis(25),
        handshake_total_timeout: Duration::from_millis(1200),
        pair_confirm_timeout: Duration::from_secs(5),
        reliable_retransmit_interval: Duration::from_millis(15),
        held_snapshot_interval: Duration::from_millis(80),
        keepalive_interval: Duration::from_millis(70),
        liveness_timeout: omniput_net::DEFAULT_LIVENESS_TIMEOUT,
    }
}

fn test_daemon_config(dir: &TempDir, name: &str) -> DaemonConfig {
    let mut net = NetConfig::loopback(name);
    net.timing = fast_timing();

    let ipc_endpoint = {
        #[cfg(unix)]
        {
            IpcEndpoint::from_path(dir.0.join("ipc").join(format!("{name}.sock")))
        }
        #[cfg(target_os = "windows")]
        {
            IpcEndpoint::from_path(format!(
                r"\\.\pipe\omniput-test-{name}-{}-{}",
                std::process::id(),
                dir.0.file_name().unwrap().to_string_lossy()
            ))
        }
    };

    let cfg_path = dir.0.join(format!("{name}.config.ctmt"));
    DaemonConfig {
        device_name: name.to_string(),
        name_overridden: false,
        listen_overridden: false,
        net,
        user_config: Default::default(),
        user_config_provenance: Default::default(),
        base_config_paths: Vec::new(),
        config_path: Some(cfg_path),
        state_path: dir.0.join(format!("{name}.state.ctmt")),
        trust_path: dir.0.join(format!("{name}.trust.ctmt")),
        ipc_endpoint,
        enable_mdns: false,
        max_grab: None,
        idle_dispatch_step: Duration::from_millis(15),
        grab_dispatch_step: Duration::from_millis(15),
        logger: Default::default(),
        clock: omniput_core::daemon::default_platform_clock(),
        network_watcher: omniput_core::net_watch::NetworkWatcherSource::Disabled,
        on_fatal: None,
        on_shutdown: None,
    }
}

fn spawn_test_daemon(cfg: DaemonConfig) -> (CoreDaemon, Arc<FakeCaptureState>, Arc<FakeEmitState>) {
    let (daemon, cap, emit, _) = spawn_test_daemon_screen(cfg, 1920, 1080);
    (daemon, cap, emit)
}

fn spawn_test_daemon_screen(
    cfg: DaemonConfig,
    width: i32,
    height: i32,
) -> (
    CoreDaemon,
    Arc<FakeCaptureState>,
    Arc<FakeEmitState>,
    Arc<FakeScreen>,
) {
    let cap = FakeCaptureState::new();
    let emit = FakeEmitState::new();
    let screen = FakeScreen::new(width, height);
    let cap_c = Arc::clone(&cap);
    let screen_c = Arc::clone(&screen);
    let emit_c = Arc::clone(&emit);
    let cap_e = Arc::clone(&cap);
    let screen_e = Arc::clone(&screen);

    let daemon = CoreDaemon::start(
        cfg,
        move || {
            Ok(FakeCaptureBackend {
                shared: cap_c,
                screen: screen_c,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakeEmitBackend {
                shared: emit_c,
                cap: cap_e,
                screen: screen_e,
                measure_tap: None,
                last_motion_at: None,
                _not_send: std::marker::PhantomData,
            })
        },
        || Ok(StaticPointerEnvironmentReader::default()),
    )
    .unwrap();
    (daemon, cap, emit, screen)
}

fn pair_daemons_via_ipc(
    a_ep: &IpcEndpoint,
    b_ep: &IpcEndpoint,
    b_addr: SocketAddr,
    delay: Option<Duration>,
    initiator_first: bool,
) {
    let sub_a = IpcClient::connect(a_ep).unwrap().subscribe().unwrap();
    let sub_b = IpcClient::connect(b_ep).unwrap().subscribe().unwrap();

    let mut client_b = IpcClient::connect(b_ep).unwrap();
    assert!(matches!(
        client_b
            .request(client_message::Kind::AcceptPairing(AcceptPairingRequest {
                duration_secs: 60,
            }))
            .unwrap(),
        daemon_response::Result::AcceptPairing(_)
    ));

    let mut client_a = IpcClient::connect(a_ep).unwrap();
    let daemon_response::Result::StartPairing(start_resp) = client_a
        .request(client_message::Kind::StartPairing(StartPairingRequest {
            target: b_addr.to_string(),
        }))
        .unwrap()
    else {
        panic!("expected StartPairingResponse");
    };

    let (id_a, code_a) = wait_ipc_pairing_req(&sub_a, Duration::from_secs(3));
    assert_eq!(id_a, start_resp.pairing_id);
    let (id_b, code_b) = wait_ipc_pairing_req(&sub_b, Duration::from_secs(3));
    assert_eq!(code_a, code_b);
    assert_eq!(code_a.len(), 6);

    if initiator_first {
        client_a
            .request(client_message::Kind::RespondPairing(
                RespondPairingRequest {
                    pairing_id: id_a,
                    accept: true,
                },
            ))
            .unwrap();
        if let Some(d) = delay {
            thread::sleep(d);
        }
        client_b
            .request(client_message::Kind::RespondPairing(
                RespondPairingRequest {
                    pairing_id: id_b,
                    accept: true,
                },
            ))
            .unwrap();
    } else {
        client_b
            .request(client_message::Kind::RespondPairing(
                RespondPairingRequest {
                    pairing_id: id_b,
                    accept: true,
                },
            ))
            .unwrap();
        if let Some(d) = delay {
            thread::sleep(d);
        }
        client_a
            .request(client_message::Kind::RespondPairing(
                RespondPairingRequest {
                    pairing_id: id_a,
                    accept: true,
                },
            ))
            .unwrap();
    }

    wait_ipc_event(&sub_a, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::PairingSucceeded(_))
    });
    wait_ipc_event(&sub_b, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::PairingSucceeded(_))
    });
    wait_ipc_event(&sub_a, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ipc_event::Kind::PeerChanged(p) if p.connected
        )
    });
    wait_ipc_event(&sub_b, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ipc_event::Kind::PeerChanged(p) if p.connected
        )
    });
}

fn wait_ipc_pairing_req(sub: &IpcSubscription, timeout: Duration) -> (u64, String) {
    match wait_ipc_event(sub, timeout, |k| {
        matches!(k, ipc_event::Kind::PairingRequested(_))
    }) {
        ipc_event::Kind::PairingRequested(req) => (req.pairing_id, req.code),
        _ => unreachable!(),
    }
}

fn wait_ipc_event(
    sub: &IpcSubscription,
    timeout: Duration,
    pred: impl Fn(&ipc_event::Kind) -> bool,
) -> ipc_event::Kind {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for IpcEvent");
        if let Some(ev) = sub.recv_event_timeout(rem).unwrap()
            && let Some(kind) = ev.kind
            && pred(&kind)
        {
            return kind;
        }
    }
}

#[test]
fn edge_hit_grabs_and_forwards_events_and_guard_releases_before_stages() {
    let dir = TempDir::new("edge-guard");
    let mut cfg_a = test_daemon_config(&dir, "laptop");
    let user_cfg_path = cfg_a.config_path.clone().unwrap();
    // Write a user config with a rule that remaps Esc -> F13 (and CapsLock -> Tab)
    // and ensure Guard (Esc x3) STILL runs before stages, legacy LeftShift+RightShift+Esc
    // does NOT trigger, and that the core NEVER modifies `user_cfg_path`.
    let rules_path = dir.0.join("rules.ctmt");
    fs::write(
        &rules_path,
        "esc-trap: (\n  when: (app: \"*\")\n  do: (\n    (remap: (Esc, F13))\n    (remap: (CapsLock, Tab))\n  )\n)\n",
    )
    .unwrap();
    let original_user_cfg = format!(
        "// user comment must stay untouched\ndevice_name: \"laptop\"\nrule_files: (\"{}\")\n",
        rules_path.display()
    );
    fs::write(&user_cfg_path, &original_user_cfg).unwrap();
    cfg_a.user_config =
        omniput_config::parse_user_config(Some(&user_cfg_path), &original_user_cfg).unwrap();

    let cfg_b = test_daemon_config(&dir, "desktop");
    let (mut daemon_a, cap_a, _emit_a, screen_a) = spawn_test_daemon_screen(cfg_a, 1920, 1080);
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    // Set layout via IPC: laptop left-of desktop.
    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "laptop".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "desktop".into(),
        }))
        .unwrap();

    // Verify state.ctmt persisted with managed header and user config was untouched.
    let state_src = fs::read_to_string(dir.0.join("laptop.state.ctmt")).unwrap();
    assert!(state_src.starts_with(MANAGED_STATE_HEADER));
    let parsed_state = parse_managed_state(None, &state_src).unwrap();
    assert_eq!(parsed_state.adjacencies.len(), 1);
    assert_eq!(
        fs::read_to_string(&user_cfg_path).unwrap(),
        original_user_cfg
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sock_mode = fs::metadata(daemon_a.ipc_endpoint().as_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600);
        let dir_mode = fs::metadata(daemon_a.ipc_endpoint().as_path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    // Subscribe to focus events on A.
    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // Trigger edge hit on Right -> grab begins!
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.5,
        output_id: 1,
    }));
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusChanged(fc)
                if fc.focus.as_ref().is_some_and(|f| f.kind == FocusKind::Remote as i32 && f.peer_name == "desktop")
        )
    });

    // CapsLock is remapped by source stage to Tab and arrives at B's fake emitter.
    cap_a.push_raw(Event::Key {
        code: KeyCode::CAPS_LOCK,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::PointerMotion { dx: 15, dy: -4 });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::TAB,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    emit_b.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 15, dy: -4 },
        Duration::from_secs(2),
    );

    // Legacy LeftShift + RightShift + Esc must NOT trigger anymore; LeftShift stays held
    // and the single Esc passes through remap stage as F13.
    cap_a.push_raw(Event::Key {
        code: KeyCode::LEFT_SHIFT,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::RIGHT_SHIFT,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::ESC,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::F13,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    assert!(cap_a.is_grabbed());
    cap_a.push_raw(Event::Key {
        code: KeyCode::ESC,
        state: KeyState::Release,
    });
    // Wait > 600ms so the single Esc above does not combine with the Esc x3 burst below.
    thread::sleep(Duration::from_millis(650));

    let emitted_before_burst = emit_b.emitted.lock().unwrap().len();
    // Guard (Esc x3 within 600ms) must release BEFORE the Esc->F13 stage on the 3rd press!
    for _ in 0..3 {
        cap_a.push_raw(Event::Key {
            code: KeyCode::ESC,
            state: KeyState::Press,
        });
        cap_a.push_raw(Event::Key {
            code: KeyCode::ESC,
            state: KeyState::Release,
        });
    }

    cap_a.wait_grabbed(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusChanged(fc)
                if fc.focus.as_ref().is_some_and(|f| f.kind == FocusKind::Local as i32)
        )
    });
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::EmergencyKeyboard as i32
                    && fr.centered_cursor
                    && fr.from_peer_name == "desktop"
        )
    });

    // Cursor must be placed at the center of the local screen (1920x1080 -> 960x540).
    let rel_place = screen_a.wait_placement_count(1, Duration::from_secs(2));
    assert!(rel_place.is_release && rel_place.centered);
    assert_eq!(screen_a.cursor(), (960, 540));

    // Held shifts sent before Esc x3 must have been released on B when leaving grab. Because
    // reliable events are delivered strictly in send order, waiting for the release guarantees
    // every preceding remapped key from the Esc burst has already been emitted on B.
    emit_b.wait_for_event_since(
        emitted_before_burst,
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    // Only 2 F13 presses (from Esc 1 and Esc 2) may appear after the burst; the 3rd Esc
    // (triggering event) must NEVER pass through the remap stage to B.
    let f13_presses_in_burst = emit_b.emitted.lock().unwrap()[emitted_before_burst..]
        .iter()
        .filter(|e| {
            **e == Event::Key {
                code: KeyCode::F13,
                state: KeyState::Press,
            }
        })
        .count();
    assert_eq!(
        f13_presses_in_burst, 2,
        "3rd Guard Esc must not pass through remap stage to peer"
    );

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn hotkey_switching_ungrabbed_and_grabbed_and_max_grab_and_emit_failure() {
    let dir = TempDir::new("hotkey-maxgrab-uipi");
    let mut cfg_a = test_daemon_config(&dir, "laptop");
    cfg_a.max_grab = Some(Duration::from_millis(250));
    let cfg_b = test_daemon_config(&dir, "winbox");

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "laptop".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "winbox".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    // 1. Ungrabbed hotkey (Super+Alt+Right) starts grab without touching edges.
    for code in [KeyCode::LEFT_META, KeyCode::LEFT_ALT, KeyCode::RIGHT] {
        cap_a.push_idle(IdleEvent::Key(Event::Key {
            code,
            state: KeyState::Press,
        }));
    }
    cap_a.wait_grabbed(true, Duration::from_secs(2));

    // 2. Grabbed hotkey (Super+Alt+Home) switches back to Home (releases grab).
    for code in [KeyCode::LEFT_META, KeyCode::LEFT_ALT, KeyCode::HOME] {
        cap_a.push_raw(Event::Key {
            code,
            state: KeyState::Press,
        });
    }
    cap_a.wait_grabbed(false, Duration::from_secs(2));

    // 3. Re-grab via IPC `go winbox`, then verify `--max-grab` (250ms) releases
    //    automatically even with zero input.
    client_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "winbox".into(),
        }))
        .unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_a.wait_grabbed(false, Duration::from_secs(2));

    // 4. Emit failure on target (e.g. Windows UIPI) triggers immediate `release_all`
    //    AND notifies controller so A releases grab automatically and centers cursor.
    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();
    client_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "winbox".into(),
        }))
        .unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    let before_rel = emit_b.release_all_count.load(Ordering::Acquire);
    emit_b.fail_next.store(true, Ordering::Release);
    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit_b.wait_release_all_at_least(before_rel + 1, Duration::from_secs(2));
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::TargetEmitFailed as i32 && fr.centered_cursor
        )
    });

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn graceful_disconnect_and_liveness_loss_release_both_sides() {
    // Part 1: Graceful disconnect releases source grab + target release_all immediately.
    {
        let dir = TempDir::new("graceful-both");
        let cfg_a = test_daemon_config(&dir, "laptop");
        let cfg_b = test_daemon_config(&dir, "desktop");

        let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
        let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

        pair_daemons_via_ipc(
            daemon_a.ipc_endpoint(),
            daemon_b.ipc_endpoint(),
            daemon_b.local_addr(),
            None,
            true,
        );

        let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
        client_a
            .request(client_message::Kind::GoPeer(GoPeerRequest {
                target: "desktop".into(),
            }))
            .unwrap();
        cap_a.wait_grabbed(true, Duration::from_secs(2));

        // Hold a key on B, then shut down A gracefully -> B calls release_all immediately.
        cap_a.push_raw(Event::Key {
            code: KeyCode::A,
            state: KeyState::Press,
        });
        emit_b.wait_for_event(
            |e| {
                *e == Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press,
                }
            },
            Duration::from_secs(2),
        );
        let rel_b_before = emit_b.release_all_count.load(Ordering::Acquire);
        daemon_a.shutdown();
        emit_b.wait_release_all_at_least(rel_b_before + 1, Duration::from_secs(1));

        // Now check the other direction: B grabs A, then A shuts down gracefully -> B releases grab.
        daemon_b.shutdown();
    }

    // Part 2: Source holds grab on target; target shuts down gracefully -> source releases grab immediately.
    {
        let dir = TempDir::new("graceful-target-leaves");
        let (mut daemon_a, cap_a, _) = spawn_test_daemon(test_daemon_config(&dir, "laptop"));
        let (mut daemon_b, _, _) = spawn_test_daemon(test_daemon_config(&dir, "desktop"));

        pair_daemons_via_ipc(
            daemon_a.ipc_endpoint(),
            daemon_b.ipc_endpoint(),
            daemon_b.local_addr(),
            None,
            true,
        );

        let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
        let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
            .unwrap()
            .subscribe()
            .unwrap();
        client_a
            .request(client_message::Kind::GoPeer(GoPeerRequest {
                target: "desktop".into(),
            }))
            .unwrap();
        cap_a.wait_grabbed(true, Duration::from_secs(2));

        daemon_b.shutdown();
        cap_a.wait_grabbed(false, Duration::from_secs(1));
        wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
            matches!(
                e,
                ipc_event::Kind::FocusReturned(fr)
                    if fr.reason == FocusReturnReason::TargetShutdown as i32 && fr.centered_cursor
            )
        });
        daemon_a.shutdown();
    }

    // Part 3: Silent packet black-hole (liveness loss) releases grab on source AND release_all on target.
    {
        let dir = TempDir::new("liveness-blackhole");
        let mut cfg_a = test_daemon_config(&dir, "laptop");
        cfg_a.net.timing.liveness_timeout = Duration::from_millis(320);
        let mut cfg_b = test_daemon_config(&dir, "desktop");
        cfg_b.net.timing.liveness_timeout = Duration::from_millis(320);
        let (mut daemon_a, cap_a, _) = spawn_test_daemon(cfg_a);
        let (mut daemon_b, _, emit_b) = spawn_test_daemon(cfg_b);

        let relay_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_a_addr = relay_a.local_addr().unwrap();
        let b_addr = daemon_b.local_addr();
        let blackhole = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let a_addr_slot = Arc::new(Mutex::new(None::<SocketAddr>));
        let fwd_to_a = relay_a.try_clone().unwrap();
        let fwd_to_b = relay_b.try_clone().unwrap();

        let t1 = {
            let blackhole = Arc::clone(&blackhole);
            let stop = Arc::clone(&stop);
            let a_slot = Arc::clone(&a_addr_slot);
            thread::spawn(move || {
                relay_a
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    if let Ok((n, src)) = relay_a.recv_from(&mut buf) {
                        *a_slot.lock().unwrap() = Some(src);
                        if !blackhole.load(Ordering::Acquire) {
                            let _ = fwd_to_b.send_to(&buf[..n], b_addr);
                        }
                    }
                }
            })
        };
        let t2 = {
            let blackhole = Arc::clone(&blackhole);
            let stop = Arc::clone(&stop);
            let a_slot = Arc::clone(&a_addr_slot);
            thread::spawn(move || {
                relay_b
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    if let Ok((n, _)) = relay_b.recv_from(&mut buf)
                        && !blackhole.load(Ordering::Acquire)
                        && let Some(a_addr) = *a_slot.lock().unwrap()
                    {
                        let _ = fwd_to_a.send_to(&buf[..n], a_addr);
                    }
                }
            })
        };

        pair_daemons_via_ipc(
            daemon_a.ipc_endpoint(),
            daemon_b.ipc_endpoint(),
            relay_a_addr,
            None,
            true,
        );

        let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
        client_a
            .request(client_message::Kind::GoPeer(GoPeerRequest {
                target: "desktop".into(),
            }))
            .unwrap();
        cap_a.wait_grabbed(true, Duration::from_secs(2));
        cap_a.push_raw(Event::Button {
            code: ButtonCode::LEFT,
            state: KeyState::Press,
        });
        emit_b.wait_for_event(
            |e| {
                *e == Event::Button {
                    code: ButtonCode::LEFT,
                    state: KeyState::Press,
                }
            },
            Duration::from_secs(2),
        );

        let rel_b_before = emit_b.release_all_count.load(Ordering::Acquire);
        // Drop all packets silently in both directions.
        blackhole.store(true, Ordering::Release);

        cap_a.wait_grabbed(false, Duration::from_secs(2));
        emit_b.wait_release_all_at_least(rel_b_before + 1, Duration::from_secs(2));

        stop.store(true, Ordering::Release);
        let _ = t1.join();
        let _ = t2.join();
        daemon_a.shutdown();
        daemon_b.shutdown();
    }
}

#[test]
fn delayed_asymmetric_ipc_pairing_and_status_and_remove() {
    for initiator_first in [true, false] {
        let dir = TempDir::new(if initiator_first {
            "ipc-pair-init-first"
        } else {
            "ipc-pair-resp-first"
        });
        let mut cfg_a = test_daemon_config(&dir, "laptop");
        cfg_a.net.timing.liveness_timeout = Duration::from_millis(320);
        let mut cfg_b = test_daemon_config(&dir, "desktop");
        cfg_b.net.timing.liveness_timeout = Duration::from_millis(320);
        let (mut daemon_a, _, _) = spawn_test_daemon(cfg_a);
        let (mut daemon_b, _, _) = spawn_test_daemon(cfg_b);

        // Delay > liveness_timeout (320ms) between confirmations on both sides.
        pair_daemons_via_ipc(
            daemon_a.ipc_endpoint(),
            daemon_b.ipc_endpoint(),
            daemon_b.local_addr(),
            Some(Duration::from_millis(500)),
            initiator_first,
        );

        let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
        let daemon_response::Result::Status(st) = client_a
            .request(client_message::Kind::GetStatus(GetStatusRequest {}))
            .unwrap()
        else {
            panic!("expected StatusResponse");
        };
        assert_eq!(st.local_name, "laptop");
        assert_eq!(st.peers.len(), 1);
        assert_eq!(st.peers[0].name, "desktop");
        assert!(st.peers[0].connected);

        // Remove peer via IPC and verify state.ctmt and trust update.
        client_a
            .request(client_message::Kind::SetLayout(SetLayoutRequest {
                subject: "laptop".into(),
                relation: LayoutRelation::LeftOf as i32,
                anchor: "desktop".into(),
            }))
            .unwrap();
        client_a
            .request(client_message::Kind::RemovePeer(RemovePeerRequest {
                target: "desktop".into(),
            }))
            .unwrap();

        let daemon_response::Result::Status(st2) = client_a
            .request(client_message::Kind::GetStatus(GetStatusRequest {}))
            .unwrap()
        else {
            panic!("expected StatusResponse");
        };
        assert!(st2.peers.is_empty());
        assert!(st2.adjacencies.is_empty());

        daemon_a.shutdown();
        daemon_b.shutdown();
    }
}

#[test]
fn three_pc_layout_and_directional_hotkey_switching() {
    let dir = TempDir::new("three-pc-layout");
    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(test_daemon_config(&dir, "laptop"));
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(test_daemon_config(&dir, "desktop"));
    let (mut daemon_c, _cap_c, emit_c) = spawn_test_daemon(test_daemon_config(&dir, "server"));

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );
    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_c.ipc_endpoint(),
        daemon_c.local_addr(),
        None,
        true,
    );

    // Arrange 3 PCs in a horizontal chain: laptop -> desktop -> server.
    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "laptop".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "desktop".into(),
        }))
        .unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "server".into(),
            relation: LayoutRelation::RightOf as i32,
            anchor: "desktop".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    // Edge hit on laptop's right edge focuses desktop.
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.5,
        output_id: 1,
    }));
    cap_a.wait_grabbed(true, Duration::from_secs(2));

    cap_a.push_raw(Event::Key {
        code: KeyCode::D,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::D,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    // Grabbed hotkey Super+Alt+Right moves from desktop -> server.
    for code in [KeyCode::LEFT_META, KeyCode::LEFT_ALT, KeyCode::RIGHT] {
        cap_a.push_raw(Event::Key {
            code,
            state: KeyState::Press,
        });
    }
    cap_a.push_raw(Event::Key {
        code: KeyCode::S,
        state: KeyState::Press,
    });
    emit_c.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::S,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    // Grabbed hotkey Super+Alt+Left moves back from server -> desktop -> laptop (Home).
    cap_a.push_raw(Event::Key {
        code: KeyCode::LEFT,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::LEFT,
        state: KeyState::Release,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::LEFT,
        state: KeyState::Press,
    });
    cap_a.wait_grabbed(false, Duration::from_secs(2));

    daemon_a.shutdown();
    daemon_b.shutdown();
    daemon_c.shutdown();
}

#[test]
fn p6c_bidirectional_edge_entry_return_unlinked_ignore_and_no_flapping() {
    let dir = TempDir::new("p6c-ab");
    let (mut daemon_a, cap_a, _emit_a, screen_a) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "laptop"), 1920, 1080);
    let (mut daemon_b, cap_b, emit_b, screen_b) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "desktop"), 2560, 1440);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "laptop".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "desktop".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));
    cap_b.wait_monitored_edge(Edge::Left, Duration::from_secs(2));

    // 1. A -> B entry across A's Right edge at ratio 0.25 places B's cursor on Left at 0.25.
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.25,
        output_id: 1,
    }));
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));

    let entry_place = screen_b.wait_placement_count(1, Duration::from_secs(2));
    assert_eq!(entry_place.edge, Edge::Left);
    assert!((entry_place.position - 0.25).abs() < 1e-6);
    assert_eq!(entry_place.x, 0);
    assert_eq!(entry_place.y, (0.25 * 1439.0f64).round() as i32);
    assert_eq!(screen_b.cursor(), (entry_place.x, entry_place.y));

    // 2. Cursor sitting / pushing against the entry edge must NOT flap back to A.
    cap_a.push_raw(Event::PointerMotion { dx: -10, dy: 0 });
    cap_a.push_raw(Event::PointerMotion { dx: 0, dy: 0 });
    thread::sleep(Duration::from_millis(180));
    assert!(
        cap_a.is_grabbed(),
        "must not flap while sitting on entry edge"
    );
    assert!(cap_b.is_controlled());
    assert_eq!(cap_b.grab_count.load(Ordering::Acquire), 0);

    // 3. While controlled, direct local edge hits on B must NEVER start B's own capture.
    cap_b.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.5,
        output_id: 1,
    }));
    thread::sleep(Duration::from_millis(50));
    assert_eq!(cap_b.grab_count.load(Ordering::Acquire), 0);

    // 4. B's unlinked edges (Top, Right, Bottom) are ignored by A.
    cap_a.push_raw(Event::PointerMotion { dx: 400, dy: -500 }); // hits Top
    cap_a.push_raw(Event::PointerMotion { dx: 2500, dy: 300 }); // hits Right
    cap_a.push_raw(Event::PointerMotion { dx: -500, dy: 1500 }); // hits Bottom
    emit_b.wait_for_event(
        |e| *e == Event::PointerMotion { dx: -500, dy: 1500 },
        Duration::from_secs(2),
    );
    thread::sleep(Duration::from_millis(60));
    assert!(cap_a.is_grabbed(), "unlinked edges on B must be ignored");

    // 5. Move inward on B, wait past cooldown, then cross B's Left edge at ratio ~0.75.
    cap_a.push_raw(Event::PointerMotion {
        dx: -1500,
        dy: -360,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::PointerMotion {
                dx: -1500,
                dy: -360,
            }
        },
        Duration::from_secs(2),
    );
    thread::sleep(Duration::from_millis(160));
    let cur_y = screen_b.cursor().1;
    let target_y = (0.75 * 1439.0f64).round() as i32;
    cap_a.push_raw(Event::PointerMotion {
        dx: -1000,
        dy: target_y - cur_y,
    });

    // A releases grab automatically (no Guard/hotkey/max-grab) and places A's cursor on Right at ~0.75.
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));

    let ret_place = screen_a.wait_placement_count(1, Duration::from_secs(2));
    assert!(ret_place.is_release);
    assert_eq!(ret_place.edge, Edge::Right);
    assert!((ret_place.position - 0.75).abs() < 0.01);
    assert_eq!(ret_place.x, 1919 - 8);
    assert!((ret_place.y - (0.75 * 1079.0f64).round() as i32).abs() <= 1);

    // 6. No flapping back from B -> A or A -> B after return.
    thread::sleep(Duration::from_millis(180));
    assert!(!cap_a.is_grabbed());
    assert_eq!(cap_b.grab_count.load(Ordering::Acquire), 0);

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p6c_three_pc_edge_handoff_forward_and_back_preserves_ratios() {
    let dir = TempDir::new("p6c-abc");
    let (mut daemon_a, cap_a, _emit_a, screen_a) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "pc-a"), 1920, 1080);
    let (mut daemon_b, cap_b, emit_b, screen_b) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "pc-b"), 2560, 1440);
    let (mut daemon_c, cap_c, emit_c, screen_c) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "pc-c"), 1280, 720);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );
    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_c.ipc_endpoint(),
        daemon_c.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "pc-a".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "pc-b".into(),
        }))
        .unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "pc-c".into(),
            relation: LayoutRelation::RightOf as i32,
            anchor: "pc-b".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));
    cap_b.wait_monitored_edge(Edge::Right, Duration::from_secs(2));
    cap_c.wait_monitored_edge(Edge::Left, Duration::from_secs(2));

    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // 1. A -> B entry at ratio 0.4.
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.4,
        output_id: 1,
    }));
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusChanged(fc)
                if fc.focus.as_ref().is_some_and(|f| f.peer_name == "pc-b")
        )
    });
    let b_entry = screen_b.wait_placement_count(1, Duration::from_secs(2));
    assert_eq!(b_entry.edge, Edge::Left);
    assert!((b_entry.position - 0.4).abs() < 1e-6);

    // 2. Move across B to B's Right edge at ratio ~0.5 -> hands focus to C (B never grabs).
    cap_a.push_raw(Event::PointerMotion { dx: 100, dy: 0 });
    emit_b.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 100, dy: 0 },
        Duration::from_secs(2),
    );
    screen_b.wait_retrigger_cooldown();
    let b_mid_y = (0.5 * 1439.0f64).round() as i32;
    let cur_b_y = screen_b.cursor().1;
    cap_a.push_raw(Event::PointerMotion {
        dx: 2600,
        dy: b_mid_y - cur_b_y,
    });

    cap_c.wait_controlled(true, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));
    assert!(cap_a.is_grabbed());
    assert_eq!(cap_b.grab_count.load(Ordering::Acquire), 0);
    assert_eq!(cap_c.grab_count.load(Ordering::Acquire), 0);

    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusChanged(fc)
                if fc.focus.as_ref().is_some_and(|f| f.peer_name == "pc-c")
        )
    });

    let c_entry = screen_c.wait_placement_count(1, Duration::from_secs(2));
    assert_eq!(c_entry.edge, Edge::Left);
    assert!((c_entry.position - 0.5).abs() < 0.01);
    assert_eq!(c_entry.x, 0);
    assert!((c_entry.y - (0.5 * 719.0f64).round() as i32).abs() <= 1);

    // Verify input from A now flows to C.
    cap_a.push_raw(Event::Key {
        code: KeyCode::K,
        state: KeyState::Press,
    });
    emit_c.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::K,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    // 3. Move inward on C, wait past cooldown, then cross C's Left edge at ~0.25 -> hands back to B!
    cap_a.push_raw(Event::PointerMotion { dx: 80, dy: 0 });
    emit_c.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 80, dy: 0 },
        Duration::from_secs(2),
    );
    screen_c.wait_retrigger_cooldown();
    let c_quarter_y = (0.25 * 719.0f64).round() as i32;
    let cur_c_y = screen_c.cursor().1;
    cap_a.push_raw(Event::PointerMotion {
        dx: -200,
        dy: c_quarter_y - cur_c_y,
    });

    cap_b.wait_controlled(true, Duration::from_secs(2));
    cap_c.wait_controlled(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusChanged(fc)
                if fc.focus.as_ref().is_some_and(|f| f.peer_name == "pc-b")
        )
    });

    let b_reentry = screen_b.wait_placement_count(2, Duration::from_secs(2));
    assert_eq!(b_reentry.edge, Edge::Right);
    assert!((b_reentry.position - 0.25).abs() < 0.01);
    assert_eq!(b_reentry.x, 2559);

    // 4. Move inward on B, wait past cooldown, then cross B's Left edge at ~0.8 -> returns to A!
    cap_a.push_raw(Event::PointerMotion { dx: -80, dy: 0 });
    emit_b.wait_for_event(
        |e| *e == Event::PointerMotion { dx: -80, dy: 0 },
        Duration::from_secs(2),
    );
    screen_b.wait_retrigger_cooldown();
    let b_80_y = (0.8 * 1439.0f64).round() as i32;
    let cur_b_y2 = screen_b.cursor().1;
    cap_a.push_raw(Event::PointerMotion {
        dx: -2700,
        dy: b_80_y - cur_b_y2,
    });

    cap_a.wait_grabbed(false, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));
    let a_ret = screen_a.wait_placement_count(1, Duration::from_secs(2));
    assert!(a_ret.is_release);
    assert_eq!(a_ret.edge, Edge::Right);
    assert!((a_ret.position - 0.8).abs() < 0.01);
    assert_eq!(cap_b.grab_count.load(Ordering::Acquire), 0);
    assert_eq!(cap_c.grab_count.load(Ordering::Acquire), 0);

    daemon_a.shutdown();
    daemon_b.shutdown();
    daemon_c.shutdown();
}

fn spawn_test_daemon_with_env(
    cfg: DaemonConfig,
    width: i32,
    height: i32,
    env: PointerEnvironment,
    curve: Option<MotionCurveFn>,
) -> (
    CoreDaemon,
    Arc<FakeCaptureState>,
    Arc<FakeEmitState>,
    Arc<FakeScreen>,
) {
    let cap = FakeCaptureState::new();
    let emit = FakeEmitState::with_curve(curve);
    let screen = FakeScreen::new(width, height);
    let cap_c = Arc::clone(&cap);
    let screen_c = Arc::clone(&screen);
    let emit_c = Arc::clone(&emit);
    let cap_e = Arc::clone(&cap);
    let screen_e = Arc::clone(&screen);

    let daemon = CoreDaemon::start(
        cfg,
        move || {
            Ok(FakeCaptureBackend {
                shared: cap_c,
                screen: screen_c,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakeEmitBackend {
                shared: emit_c,
                cap: cap_e,
                screen: screen_e,
                measure_tap: None,
                last_motion_at: None,
                _not_send: std::marker::PhantomData,
            })
        },
        move || Ok(StaticPointerEnvironmentReader::new(env)),
    )
    .unwrap();
    (daemon, cap, emit, screen)
}

fn spawn_test_daemon_with_fake_env_reader(
    cfg: DaemonConfig,
    width: i32,
    height: i32,
    env_state: Arc<FakeEnvState>,
) -> (
    CoreDaemon,
    Arc<FakeCaptureState>,
    Arc<FakeEmitState>,
    Arc<FakeScreen>,
) {
    let cap = FakeCaptureState::new();
    let emit = FakeEmitState::new();
    let screen = FakeScreen::new(width, height);
    let cap_c = Arc::clone(&cap);
    let screen_c = Arc::clone(&screen);
    let emit_c = Arc::clone(&emit);
    let cap_e = Arc::clone(&cap);
    let screen_e = Arc::clone(&screen);

    let daemon = CoreDaemon::start(
        cfg,
        move || {
            Ok(FakeCaptureBackend {
                shared: cap_c,
                screen: screen_c,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakeEmitBackend {
                shared: emit_c,
                cap: cap_e,
                screen: screen_e,
                measure_tap: None,
                last_motion_at: None,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakePointerEnvironmentReader {
                shared: env_state,
                last_seen_rev: 0,
                _not_send: std::marker::PhantomData,
            })
        },
    )
    .unwrap();
    (daemon, cap, emit, screen)
}

#[test]
fn output_changes_reach_subscribers_on_both_pcs() {
    let dir = TempDir::new("outputs-changed");
    let env_with = |widths: &[i32]| PointerEnvironment {
        outputs: widths
            .iter()
            .enumerate()
            .map(|(i, &width)| ScreenOutput {
                name: format!("DP-{}", i + 1),
                x: widths[..i].iter().sum(),
                y: 0,
                width,
                height: 1080,
                scale: 1.0,
                dpi: 96,
                primary: i == 0,
            })
            .collect(),
        ..Default::default()
    };
    let env_state = FakeEnvState::new(env_with(&[1920]), false);
    let (mut daemon_a, _, _, _) = spawn_test_daemon_with_fake_env_reader(
        test_daemon_config(&dir, "pc-a"),
        1920,
        1080,
        Arc::clone(&env_state),
    );
    let (mut daemon_b, _, _, _) = spawn_test_daemon_with_env(
        test_daemon_config(&dir, "pc-b"),
        1920,
        1080,
        PointerEnvironment::default(),
        None,
    );
    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();
    let sub_b = IpcClient::connect(daemon_b.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();
    env_state.push_env(env_with(&[1920, 2560]));

    for (sub, is_local) in [(&sub_a, true), (&sub_b, false)] {
        let deadline = Instant::now() + Duration::from_secs(3);
        let pc = loop {
            assert!(Instant::now() < deadline, "no OutputsChanged event");
            let ev = sub.recv_event_timeout(Duration::from_millis(100)).unwrap();
            if let Some(ipc_event::Kind::OutputsChanged(ev)) = ev.and_then(|e| e.kind) {
                let pc = ev.pc.unwrap();
                if pc.outputs.len() == 2 {
                    break pc;
                }
            }
        };
        assert_eq!(pc.pc_name, "pc-a");
        assert_eq!(pc.is_local, is_local);
        assert_eq!((pc.outputs[1].x, pc.outputs[1].width), (1920, 2560));
    }

    // A module that registers later starts from the same picture.
    let mut module = IpcClient::connect(daemon_b.ipc_endpoint()).unwrap();
    let resp = module
        .request(client_message::Kind::RegisterModule(
            RegisterModuleRequest {
                name: "tablet".to_string(),
                protocol_version: 1,
                max_blob_bytes: 0,
            },
        ))
        .unwrap();
    let daemon_response::Result::RegisterModule(reg) = resp else {
        panic!("unexpected response: {resp:?}");
    };
    assert!(reg.outputs[0].is_local);
    assert!(
        reg.outputs
            .iter()
            .any(|pc| pc.pc_name == "pc-a" && pc.outputs.len() == 2)
    );

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p7a_status_shows_both_pcs_live_pointer_settings() {
    let dir = TempDir::new("p7a-status-settings");

    let linux_env = PointerEnvironment {
        settings: OsPointerSettings {
            os: "hyprland".to_string(),
            windows: None,
            hyprland: Some(HyprlandPointerSettings {
                sensitivity: Some(-0.25),
                accel_profile: Some("flat".to_string()),
                devices: vec![HyprlandDevicePointer {
                    name: "logitech-g-pro".to_string(),
                    default_speed: Some(0.0),
                    sensitivity: Some(-0.25),
                    accel_profile: Some("flat".to_string()),
                }],
            }),
        },
        outputs: vec![ScreenOutput {
            name: "DP-1".to_string(),
            x: 0,
            y: 0,
            width: 2048,
            height: 1152,
            scale: 1.25,
            dpi: 120,
            primary: true,
        }],
    };
    let win_env = PointerEnvironment {
        settings: OsPointerSettings {
            os: "windows".to_string(),
            windows: Some(WindowsPointerSettings {
                speed: 14,
                enhance_pointer_precision: true,
                threshold1: 6,
                threshold2: 10,
            }),
            hyprland: None,
        },
        outputs: vec![ScreenOutput {
            name: "DISPLAY1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            dpi: 96,
            primary: true,
        }],
    };

    let (mut daemon_linux, _, _, _) = spawn_test_daemon_with_env(
        test_daemon_config(&dir, "linux-pc"),
        2048,
        1152,
        linux_env,
        None,
    );
    let (mut daemon_win, _, _, _) = spawn_test_daemon_with_env(
        test_daemon_config(&dir, "win-pc"),
        1920,
        1080,
        win_env,
        None,
    );

    pair_daemons_via_ipc(
        daemon_linux.ipc_endpoint(),
        daemon_win.ipc_endpoint(),
        daemon_win.local_addr(),
        None,
        true,
    );

    let mut client_linux = IpcClient::connect(daemon_linux.ipc_endpoint()).unwrap();
    let mut client_win = IpcClient::connect(daemon_win.ipc_endpoint()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let st_linux = client_linux.status().unwrap();
        let st_win = client_win.status().unwrap();

        let linux_has_win = st_linux
            .peers
            .iter()
            .find(|p| p.name == "win-pc")
            .and_then(|p| p.pointer_settings.as_ref())
            .and_then(|ps| ps.windows.as_ref())
            .is_some_and(|w| w.speed == 14 && w.enhance_pointer_precision);
        let win_has_linux = st_win
            .peers
            .iter()
            .find(|p| p.name == "linux-pc")
            .and_then(|p| p.pointer_settings.as_ref())
            .and_then(|ps| ps.hyprland.as_ref())
            .is_some_and(|h| {
                h.sensitivity_set
                    && (h.sensitivity - (-0.25)).abs() < 1e-6
                    && h.accel_profile == "flat"
            });

        if linux_has_win && win_has_linux {
            // Also verify local_pointer_settings on both.
            assert_eq!(
                st_linux
                    .local_pointer_settings
                    .as_ref()
                    .and_then(|s| s.hyprland.as_ref())
                    .map(|h| h.devices.len()),
                Some(1)
            );
            assert_eq!(
                st_win
                    .local_pointer_settings
                    .as_ref()
                    .and_then(|s| s.windows.as_ref())
                    .map(|w| w.speed),
                Some(14)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for peer pointer settings in status"
        );
        thread::sleep(Duration::from_millis(20));
    }

    daemon_linux.shutdown();
    daemon_win.shutdown();
}

#[test]
fn p7a_pointer_measure_flow_with_synthetic_acceleration_and_edge_clamping() {
    let dir = TempDir::new("p7a-measure-flow");

    let ctrl_env = PointerEnvironment {
        settings: OsPointerSettings {
            os: "hyprland".to_string(),
            windows: None,
            hyprland: Some(HyprlandPointerSettings {
                sensitivity: Some(0.0),
                accel_profile: Some("flat".to_string()),
                devices: Vec::new(),
            }),
        },
        outputs: vec![ScreenOutput {
            name: "DP-1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            dpi: 96,
            primary: true,
        }],
    };
    let target_env = PointerEnvironment {
        settings: OsPointerSettings {
            os: "windows".to_string(),
            windows: Some(WindowsPointerSettings {
                speed: 10,
                enhance_pointer_precision: true,
                threshold1: 6,
                threshold2: 10,
            }),
            hyprland: None,
        },
        outputs: vec![ScreenOutput {
            name: "DISPLAY1".to_string(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            scale: 1.5,
            dpi: 144,
            primary: true,
        }],
    };

    // Known synthetic acceleration curve on the controlled PC's fake emitter:
    // - slow (< 0.5 counts/ms): 1.0 px/count
    // - medium (0.5..2.0 counts/ms): 1.5 px/count
    // - fast / very fast (>= 2.0 counts/ms): 3.0 px/count
    let accel_curve: MotionCurveFn = Box::new(|dx, dy, dt| {
        let dt_ms = (dt.as_secs_f64() * 1000.0).max(0.5);
        let speed = (f64::from(dx).hypot(f64::from(dy))) / dt_ms;
        let gain = if speed < 0.5 {
            1.0
        } else if speed < 2.0 {
            1.5
        } else {
            3.0
        };
        (
            (f64::from(dx) * gain).round() as i32,
            (f64::from(dy) * gain).round() as i32,
        )
    });

    let (mut daemon_ctrl, cap_ctrl, _, _) = spawn_test_daemon_with_env(
        test_daemon_config(&dir, "controller"),
        1920,
        1080,
        ctrl_env,
        None,
    );
    let (mut daemon_target, cap_target, emit_target, screen_target) = spawn_test_daemon_with_env(
        test_daemon_config(&dir, "target"),
        2560,
        1440,
        target_env,
        Some(accel_curve),
    );

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_target.ipc_endpoint(),
        daemon_target.local_addr(),
        None,
        true,
    );

    // Switch focus to target via GoPeer so target enters controlled mode.
    let mut client_ctrl = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    client_ctrl.go_peer("target").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_target.wait_controlled(true, Duration::from_secs(2));

    // Place target cursor near center before starting measurement.
    *screen_target.cursor.lock().unwrap() = (400, 700);

    // Start a 2-second measurement window via IPC (travels over control channel).
    let ep_ctrl = daemon_ctrl.ipc_endpoint().clone();
    let measure_handle = thread::spawn(move || {
        let mut c = IpcClient::connect(&ep_ctrl).unwrap();
        c.measure_pointer("target", 2).unwrap()
    });

    // Give control plane a brief moment to deliver PointerMeasureStart and arm the tap.
    thread::sleep(Duration::from_millis(120));

    // 1. Slow moves: dx=3 every 20ms (~0.15 counts/ms -> slow bucket, gain = 1.0)
    for _ in 0..8 {
        cap_ctrl.push_raw(Event::PointerMotion { dx: 3, dy: 0 });
        thread::sleep(Duration::from_millis(20));
    }

    // 2. Medium moves: dx=12 every 10ms (~1.2 counts/ms -> medium bucket, gain = 1.5)
    for _ in 0..8 {
        cap_ctrl.push_raw(Event::PointerMotion { dx: 12, dy: 0 });
        thread::sleep(Duration::from_millis(10));
    }

    // 3. Fast moves: dx=35 every 5ms (~7.0 counts/ms -> very fast bucket, gain = 3.0)
    for _ in 0..8 {
        cap_ctrl.push_raw(Event::PointerMotion { dx: 35, dy: 0 });
        thread::sleep(Duration::from_millis(5));
    }

    // 4. Edge-clamped move against Top edge (unlinked in layout): must be excluded!
    cap_ctrl.push_raw(Event::PointerMotion { dx: 0, dy: -2000 });
    emit_target.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 0, dy: -2000 },
        Duration::from_secs(2),
    );
    thread::sleep(Duration::from_millis(20));
    cap_ctrl.push_raw(Event::PointerMotion { dx: 0, dy: -200 });

    let resp = measure_handle.join().unwrap();

    assert_eq!(resp.peer_name, "target");
    assert_eq!(
        AccelVerdict::try_from(resp.verdict).unwrap(),
        AccelVerdict::AccelerationApplied
    );
    assert!(
        resp.excluded_clamped_samples >= 1,
        "expected edge-clamped top-edge moves to be excluded, got {}",
        resp.excluded_clamped_samples
    );
    assert_eq!(resp.outputs.len(), 1);
    assert_eq!(resp.outputs[0].name, "DISPLAY1");
    assert_eq!(resp.outputs[0].width, 2560);
    assert_eq!(resp.outputs[0].height, 1440);
    assert_eq!(resp.outputs[0].dpi, 144);
    assert!(
        resp.pointer_settings
            .as_ref()
            .and_then(|s| s.windows.as_ref())
            .is_some_and(|w| w.enhance_pointer_precision)
    );

    let slow_r = resp.slow_px_per_count;
    let fast_r = resp.fast_px_per_count;
    assert!(resp.has_slow_ratio && resp.has_fast_ratio);
    assert!(
        (slow_r - 1.0).abs() < 0.25,
        "expected slow ratio ~1.0, got {slow_r}"
    );
    assert!(
        (fast_r - 3.0).abs() < 0.35,
        "expected fast ratio ~3.0, got {fast_r}"
    );

    daemon_ctrl.shutdown();
    daemon_target.shutdown();
}

#[test]
fn blocking_env_reader_never_delays_emitted_input_or_status() {
    let dir = TempDir::new("blocking-env-reader");

    let initial_env = PointerEnvironment {
        settings: OsPointerSettings {
            os: "windows".to_string(),
            windows: Some(WindowsPointerSettings {
                speed: 12,
                enhance_pointer_precision: false,
                threshold1: 0,
                threshold2: 0,
            }),
            hyprland: None,
        },
        outputs: vec![ScreenOutput {
            name: "DISPLAY1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            dpi: 96,
            primary: true,
        }],
    };
    let env_state = FakeEnvState::new(initial_env.clone(), true);

    let (mut daemon_ctrl, cap_ctrl, _, _) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "ctrl-pc"), 1920, 1080);
    let (mut daemon_target, cap_target, emit_target, _) = spawn_test_daemon_with_fake_env_reader(
        test_daemon_config(&dir, "slow-env-pc"),
        1920,
        1080,
        Arc::clone(&env_state),
    );

    // Wait until the environment reader thread is actively blocked inside `read_environment()`.
    let enter_deadline = Instant::now() + Duration::from_secs(2);
    while !env_state.read_entered.load(Ordering::Acquire) {
        assert!(
            Instant::now() < enter_deadline,
            "timed out waiting for env reader thread to enter read_environment"
        );
        thread::sleep(Duration::from_millis(5));
    }

    // `status` must answer immediately from core's latest snapshot without waiting on the reader.
    let mut client_target = IpcClient::connect(daemon_target.ipc_endpoint()).unwrap();
    let status_start = Instant::now();
    let st_while_blocked = client_target.status().unwrap();
    assert!(
        status_start.elapsed() < Duration::from_millis(300),
        "status blocked waiting on env reader: {:?}",
        status_start.elapsed()
    );
    assert_eq!(
        st_while_blocked
            .local_pointer_settings
            .as_ref()
            .and_then(|s| s.windows.as_ref()),
        None
    );

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_target.ipc_endpoint(),
        daemon_target.local_addr(),
        None,
        true,
    );

    let mut client_ctrl = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    client_ctrl.go_peer("slow-env-pc").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_target.wait_controlled(true, Duration::from_secs(2));

    // Injected input must arrive promptly on `slow-env-pc` while `read_environment()` is STILL blocked.
    let input_start = Instant::now();
    let motion = Event::PointerMotion { dx: 17, dy: -9 };
    let key = Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    };
    cap_ctrl.push_raw(motion);
    cap_ctrl.push_raw(key);
    emit_target.wait_for_event(|e| *e == motion, Duration::from_millis(400));
    emit_target.wait_for_event(|e| *e == key, Duration::from_millis(400));
    assert!(
        input_start.elapsed() < Duration::from_millis(500),
        "emitted input was delayed by blocking env reader: {:?}",
        input_start.elapsed()
    );
    assert!(
        env_state.read_block_until_released.load(Ordering::Acquire),
        "reader should still have been blocked during input injection"
    );

    // Unblock the reader and confirm both local status and the connected peer receive the snapshot.
    env_state.release_reads_with_env(initial_env);
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let st_local = client_target.status().unwrap();
        let st_peer = client_ctrl.status().unwrap();
        let local_ok = st_local
            .local_pointer_settings
            .as_ref()
            .and_then(|s| s.windows.as_ref())
            .is_some_and(|w| w.speed == 12);
        let peer_ok = st_peer
            .peers
            .iter()
            .find(|p| p.name == "slow-env-pc")
            .and_then(|p| p.pointer_settings.as_ref())
            .and_then(|s| s.windows.as_ref())
            .is_some_and(|w| w.speed == 12);
        if local_ok && peer_ok {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for initial env snapshot to reach status and peer"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Subsequent change notification pushes the updated settings to connected peers automatically.
    let updated_env = PointerEnvironment {
        settings: OsPointerSettings {
            os: "windows".to_string(),
            windows: Some(WindowsPointerSettings {
                speed: 18,
                enhance_pointer_precision: true,
                threshold1: 6,
                threshold2: 10,
            }),
            hyprland: None,
        },
        outputs: vec![ScreenOutput {
            name: "DISPLAY1".to_string(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            scale: 1.25,
            dpi: 120,
            primary: true,
        }],
    };
    env_state.push_env(updated_env);
    let update_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let st_peer = client_ctrl.status().unwrap();
        let updated_ok = st_peer
            .peers
            .iter()
            .find(|p| p.name == "slow-env-pc")
            .and_then(|p| p.pointer_settings.as_ref())
            .and_then(|s| s.windows.as_ref())
            .is_some_and(|w| w.speed == 18 && w.enhance_pointer_precision);
        if updated_ok {
            break;
        }
        assert!(
            Instant::now() < update_deadline,
            "timed out waiting for changed env snapshot on peer"
        );
        thread::sleep(Duration::from_millis(20));
    }

    daemon_ctrl.shutdown();
    daemon_target.shutdown();
}

#[test]
fn p7_target_cannot_inject_releases_controller_with_center_cursor() {
    let dir = TempDir::new("p7-target-returns");
    let (mut daemon_a, cap_a, _emit_a, screen_a) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "controller"), 1920, 1080);
    let (mut daemon_b, cap_b, emit_b, _screen_b) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "target"), 2560, 1440);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "controller".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "target".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // 1. Target reports higher-integrity foreground window -> controller releases & centers.
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.2,
        output_id: 1,
    }));
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));

    cap_b.push_idle(IdleEvent::CannotInject(
        CannotInjectReason::HigherIntegrityForeground,
    ));
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::TargetHigherIntegrity as i32
                    && fr.centered_cursor
                    && fr.from_peer_name == "target"
        )
    });
    let place1 = screen_a.wait_placement_count(1, Duration::from_secs(2));
    assert!(place1.is_release && place1.centered);
    assert_eq!(screen_a.cursor(), (960, 540));

    // When condition clears, nothing automatic happens until user crosses again.
    thread::sleep(Duration::from_millis(80));
    assert!(!cap_a.is_grabbed());
    assert!(!cap_b.is_controlled());

    // 2. Target reports injection failure via EmitAlert -> controller releases & centers.
    thread::sleep(Duration::from_millis(160));
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.6,
        output_id: 1,
    }));
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));
    while !emit_b.controlled.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(5));
    }

    emit_b.push_alert(EmitAlert::CannotInject {
        reason: CannotInjectReason::EmitFailed,
        detail: "synthetic emit alert".to_string(),
    });
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::TargetEmitFailed as i32 && fr.centered_cursor
        )
    });
    let place2 = screen_a.wait_placement_count(2, Duration::from_secs(2));
    assert!(place2.is_release && place2.centered);
    assert_eq!(screen_a.cursor(), (960, 540));

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p7_mouse_two_button_hold_and_custom_keyboard_emergency_center_cursor_and_release_held() {
    let dir = TempDir::new("p7-emergencies");
    let mut cfg_a = test_daemon_config(&dir, "controller");
    let rules_path = dir.0.join("rules.ctmt");
    fs::write(
        &rules_path,
        "f12-trap: (\n  when: (app: \"*\")\n  do: (\n    (remap: (F12, F14))\n  )\n)\n",
    )
    .unwrap();
    let user_cfg_src = format!(
        "device_name: \"controller\"\nemergency: (\n  key: F12\n  count: 2\n  window_ms: 400\n)\nrule_files: (\"{}\")\n",
        rules_path.display()
    );
    let user_cfg_path = cfg_a.config_path.clone().unwrap();
    fs::write(&user_cfg_path, &user_cfg_src).unwrap();
    cfg_a.user_config =
        omniput_config::parse_user_config(Some(&user_cfg_path), &user_cfg_src).unwrap();

    let (mut daemon_a, cap_a, _emit_a, screen_a) = spawn_test_daemon_screen(cfg_a, 2560, 1440);
    let (mut daemon_b, _cap_b, emit_b, _screen_b) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "target"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // 1. Custom keyboard emergency (F12 x2 within 400 ms):
    //    - Esc x3 must NOT trigger when F12 is configured
    //    - Slow F12 taps (> 400 ms) must NOT trigger
    //    - Rapid F12 x2 MUST trigger before F12->F14 stage on the 2nd press, and center cursor!
    client_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "target".into(),
        }))
        .unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));

    for _ in 0..3 {
        cap_a.push_raw(Event::Key {
            code: KeyCode::ESC,
            state: KeyState::Press,
        });
        cap_a.push_raw(Event::Key {
            code: KeyCode::ESC,
            state: KeyState::Release,
        });
    }
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    assert!(
        cap_a.is_grabbed(),
        "Esc x3 must not trigger when F12 is configured"
    );

    cap_a.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Release,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::F14,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    thread::sleep(Duration::from_millis(450));
    assert!(cap_a.is_grabbed());

    let before_f12 = emit_b.emitted.lock().unwrap().len();
    let release_before = emit_b.release_all_count.load(Ordering::Acquire);
    cap_a.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Release,
    });
    thread::sleep(Duration::from_millis(80));
    assert!(
        cap_a.is_grabbed(),
        "slow F12 taps (>400ms) must not trigger"
    );

    // Now tap F12 rapidly -> triggers!
    cap_a.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::EmergencyKeyboard as i32 && fr.centered_cursor
        )
    });
    let p_kbd = screen_a.wait_placement_count(1, Duration::from_secs(2));
    assert!(p_kbd.is_release && p_kbd.centered);
    assert_eq!(screen_a.cursor(), (1280, 720));

    emit_b.wait_for_event_since(
        before_f12,
        |e| {
            *e == Event::Key {
                code: KeyCode::F14,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    emit_b.wait_release_all_at_least(release_before + 1, Duration::from_secs(2));
    let f14_count = emit_b.emitted.lock().unwrap()[before_f12..]
        .iter()
        .filter(|e| {
            **e == Event::Key {
                code: KeyCode::F14,
                state: KeyState::Press,
            }
        })
        .count();
    assert_eq!(
        f14_count, 1,
        "only the first F12 press should remap to F14; the triggering 2nd press must be eaten by Guard"
    );

    // 2. Mouse-only emergency: holding Left+Right together for 2s returns home,
    //    releases both held buttons on target, and places cursor at center.
    client_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "target".into(),
        }))
        .unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));

    // Hold Left+Right for 1.2s then release Right -> must NOT trigger.
    cap_a.push_raw(Event::Button {
        code: ButtonCode::LEFT,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Button {
        code: ButtonCode::RIGHT,
        state: KeyState::Press,
    });
    thread::sleep(Duration::from_millis(1200));
    assert!(cap_a.is_grabbed());
    cap_a.push_raw(Event::Button {
        code: ButtonCode::RIGHT,
        state: KeyState::Release,
    });
    thread::sleep(Duration::from_millis(1000));
    assert!(
        cap_a.is_grabbed(),
        "holding only LEFT after releasing RIGHT must not trigger"
    );

    // Now press RIGHT again and hold both for 2.0s -> triggers and releases both on target!
    cap_a.push_raw(Event::Button {
        code: ButtonCode::RIGHT,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Button {
                code: ButtonCode::RIGHT,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    let rel_before = emit_b.release_all_count.load(Ordering::Acquire);
    cap_a.wait_grabbed(false, Duration::from_secs(4));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::EmergencyMouse as i32 && fr.centered_cursor
        )
    });
    let p_mouse = screen_a.wait_placement_count(2, Duration::from_secs(2));
    assert!(p_mouse.is_release && p_mouse.centered);
    assert_eq!(screen_a.cursor(), (1280, 720));

    // Target must have released all held buttons (via explicit release and/or release_all).
    emit_b.wait_release_all_at_least(rel_before + 1, Duration::from_secs(2));

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p7b1_per_target_pointer_speed_remainder_carry_wheel_and_target_switch() {
    let dir = TempDir::new("p7b1-speed");
    let mut cfg_ctrl = test_daemon_config(&dir, "controller");
    let cfg_path = cfg_ctrl.config_path.clone().unwrap();
    let cfg_src =
        "device_name: \"controller\"\npointer: (\n  speed: (\n    target_a: 1.5\n  )\n)\n";
    fs::write(&cfg_path, cfg_src).unwrap();
    cfg_ctrl.user_config = omniput_config::parse_user_config(Some(&cfg_path), cfg_src).unwrap();

    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, _scr_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_a, _cap_a, emit_a, _scr_a) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "target_a"), 1920, 1080);
    let (mut daemon_b, _cap_b, emit_b, _scr_b) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "target_b"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_a.ipc_endpoint(),
        daemon_a.local_addr(),
        None,
        true,
    );
    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    let st = client.status().unwrap();
    let peer_a = st.peers.iter().find(|p| p.name == "target_a").unwrap();
    let peer_b = st.peers.iter().find(|p| p.name == "target_b").unwrap();
    assert!((peer_a.pointer_speed_factor - 1.5).abs() < 1e-9);
    assert_eq!(
        peer_a.pointer_speed_source,
        ConfigValueSource::Config as i32
    );
    assert!((peer_b.pointer_speed_factor - 1.0).abs() < 1e-9);
    assert_eq!(
        peer_b.pointer_speed_source,
        ConfigValueSource::Default as i32
    );

    // Focus target_a (1.5x): 10 moves of (1, -1) -> total (15, -15); wheel is untouched.
    client.go_peer("target_a").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));

    let before_a = emit_a.emitted.lock().unwrap().len();
    for _ in 0..10 {
        cap_ctrl.push_raw(Event::PointerMotion { dx: 1, dy: -1 });
    }
    // Leave a 0.5 remainder on X before switching, plus a wheel scroll event.
    cap_ctrl.push_raw(Event::PointerMotion { dx: 1, dy: 0 });
    cap_ctrl.push_raw(Event::Scroll {
        vertical: 120,
        horizontal: -60,
    });
    emit_a.wait_for_event(
        |e| {
            *e == Event::Scroll {
                vertical: 120,
                horizontal: -60,
            }
        },
        Duration::from_secs(2),
    );
    let (sum_ax, sum_ay) = emit_a.emitted.lock().unwrap()[before_a..].iter().fold(
        (0i32, 0i32),
        |(sx, sy), ev| match ev {
            Event::PointerMotion { dx, dy } => (sx + dx, sy + dy),
            _ => (sx, sy),
        },
    );
    assert_eq!((sum_ax, sum_ay), (16, -15));

    // Switch directly to unlisted target_b (default 1.0x): remainder must reset so (1, 0) -> (1, 0).
    client.go_peer("target_b").unwrap();
    // Wait until controller has finished switching focus to target_b.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let cur = client.status().unwrap().focus.unwrap();
        if cur.peer_name == "target_b" {
            break;
        }
        assert!(Instant::now() < deadline, "timed out switching to target_b");
        thread::sleep(Duration::from_millis(10));
    }

    let before_b = emit_b.emitted.lock().unwrap().len();
    cap_ctrl.push_raw(Event::PointerMotion { dx: 1, dy: 0 });
    cap_ctrl.push_raw(Event::Scroll {
        vertical: -120,
        horizontal: 0,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Scroll {
                vertical: -120,
                horizontal: 0,
            }
        },
        Duration::from_secs(2),
    );
    let motions_b: Vec<(i32, i32)> = emit_b.emitted.lock().unwrap()[before_b..]
        .iter()
        .filter_map(|ev| match *ev {
            Event::PointerMotion { dx, dy } => Some((dx, dy)),
            _ => None,
        })
        .collect();
    assert_eq!(motions_b, vec![(1, 0)]);

    daemon_ctrl.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p7b1_pointer_speed_runtime_override_reset_and_cleared_by_config_change() {
    let dir = TempDir::new("p7b1-speed-override");
    let mut cfg_ctrl = test_daemon_config(&dir, "controller");
    let cfg_path = cfg_ctrl.config_path.clone().unwrap();
    let cfg_src = "device_name: \"controller\"\npointer: (\n  speed: (\n    winbox: 1.4\n    linuxbox: 0.8\n  )\n)\n";
    fs::write(&cfg_path, cfg_src).unwrap();
    cfg_ctrl.user_config = omniput_config::parse_user_config(Some(&cfg_path), cfg_src).unwrap();

    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, _scr_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_win, _cap_win, emit_win, _scr_win) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "winbox"), 1920, 1080);
    let (mut daemon_lin, _cap_lin, _emit_lin, _scr_lin) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "linuxbox"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_win.ipc_endpoint(),
        daemon_win.local_addr(),
        None,
        true,
    );
    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_lin.ipc_endpoint(),
        daemon_lin.local_addr(),
        None,
        true,
    );

    let mut client = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    let sub = IpcClient::connect(daemon_ctrl.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // Start driving winbox, then apply `pointer speed winbox 2.0` live.
    client.go_peer("winbox").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));

    let speed_resp = client
        .set_pointer_speed("winbox", Some(2.0), false)
        .unwrap();
    assert!((speed_resp.effective_factor - 2.0).abs() < 1e-9);
    assert_eq!(speed_resp.source, ConfigValueSource::Runtime as i32);
    assert!(!speed_resp.saved);

    let before = emit_win.emitted.lock().unwrap().len();
    cap_ctrl.push_raw(Event::PointerMotion { dx: 3, dy: -2 });
    emit_win.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 6, dy: -4 },
        Duration::from_secs(2),
    );
    assert!(
        emit_win.emitted.lock().unwrap()[before..]
            .contains(&Event::PointerMotion { dx: 6, dy: -4 })
    );

    // Edit config via atomic rename changing only linuxbox's factor -> winbox runtime override MUST stay!
    let tmp_path = dir.0.join("config.ctmt.tmp");
    fs::write(
        &tmp_path,
        "device_name: \"controller\"\npointer: (\n  speed: (\n    winbox: 1.4\n    linuxbox: 0.9\n  )\n)\n",
    )
    .unwrap();
    fs::rename(&tmp_path, &cfg_path).unwrap();
    wait_ipc_event(&sub, Duration::from_secs(3), |e| {
        matches!(e, ipc_event::Kind::ConfigReloaded(_))
    });

    let st1 = client.status().unwrap();
    let win1 = st1.peers.iter().find(|p| p.name == "winbox").unwrap();
    let lin1 = st1.peers.iter().find(|p| p.name == "linuxbox").unwrap();
    assert!((win1.pointer_speed_factor - 2.0).abs() < 1e-9);
    assert_eq!(win1.pointer_speed_source, ConfigValueSource::Runtime as i32);
    assert!((lin1.pointer_speed_factor - 0.9).abs() < 1e-9);
    assert_eq!(lin1.pointer_speed_source, ConfigValueSource::Config as i32);

    // Edit config changing winbox's factor to 1.6 -> winbox runtime override MUST be cleared!
    fs::write(
        &tmp_path,
        "device_name: \"controller\"\npointer: (\n  speed: (\n    winbox: 1.6\n    linuxbox: 0.9\n  )\n)\n",
    )
    .unwrap();
    fs::rename(&tmp_path, &cfg_path).unwrap();
    wait_ipc_event(&sub, Duration::from_secs(3), |e| {
        matches!(e, ipc_event::Kind::ConfigReloaded(_))
    });

    let st2 = client.status().unwrap();
    let win2 = st2.peers.iter().find(|p| p.name == "winbox").unwrap();
    assert!((win2.pointer_speed_factor - 1.6).abs() < 1e-9);
    assert_eq!(win2.pointer_speed_source, ConfigValueSource::Config as i32);

    // Explicit `pointer speed <pc> reset` drops a runtime override back to config (1.6).
    let set2 = client
        .set_pointer_speed("winbox", Some(2.5), false)
        .unwrap();
    assert_eq!(set2.source, ConfigValueSource::Runtime as i32);
    let reset = client.set_pointer_speed("winbox", None, false).unwrap();
    assert!((reset.effective_factor - 1.6).abs() < 1e-9);
    assert_eq!(reset.source, ConfigValueSource::Config as i32);

    daemon_ctrl.shutdown();
    daemon_win.shutdown();
    daemon_lin.shutdown();
}

#[test]
fn p7b1_hot_reload_created_later_invalid_retention_and_restart_required() {
    let dir = TempDir::new("p7b1-hot-reload");
    let cfg_ctrl = test_daemon_config(&dir, "controller");
    let cfg_path = cfg_ctrl.config_path.clone().unwrap();
    assert!(
        !cfg_path.exists(),
        "config.ctmt should not exist before daemon start"
    );

    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, _scr_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let original_listen = daemon_ctrl.local_addr().to_string();
    let (mut daemon_tgt, _cap_tgt, emit_tgt, _scr_tgt) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "target"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_tgt.ipc_endpoint(),
        daemon_tgt.local_addr(),
        None,
        true,
    );

    let mut client = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    let sub = IpcClient::connect(daemon_ctrl.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // Initially loaded from built-in defaults (file absent).
    let st0 = client.status().unwrap();
    let cfg0 = st0.config.unwrap();
    assert_eq!(cfg0.state, ConfigLoadState::Loaded as i32);
    assert!(!cfg0.file_exists);

    // 1. Create config.ctmt AFTER daemon start with custom speed, hotkeys, and emergency.
    let valid_v1 = r#"device_name: "controller"
hotkeys: (
  switch_left: (LeftCtrl, LeftAlt, Left)
  switch_right: (LeftCtrl, LeftAlt, Right)
  home: (LeftCtrl, LeftAlt, End)
)
emergency: (
  key: F12
  count: 2
  window_ms: 400
)
pointer: (
  speed: (
    target: 2.0
  )
)
"#;
    fs::write(&cfg_path, valid_v1).unwrap();
    wait_ipc_event(
        &sub,
        Duration::from_secs(3),
        |e| matches!(e, ipc_event::Kind::ConfigReloaded(ev) if ev.restart_required.is_empty()),
    );

    let st1 = client.status().unwrap();
    assert!(st1.config.as_ref().unwrap().file_exists);
    assert_eq!(
        st1.config.as_ref().unwrap().state,
        ConfigLoadState::Loaded as i32
    );

    // Verify new factor (2.0x) and new hotkey (Ctrl+Alt+End) and new emergency (F12 x2).
    client.go_peer("target").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_ctrl.push_raw(Event::PointerMotion { dx: 4, dy: -3 });
    emit_tgt.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 8, dy: -6 },
        Duration::from_secs(2),
    );
    // Custom home hotkey (LeftCtrl + LeftAlt + End) returns home.
    for code in [KeyCode::LEFT_CTRL, KeyCode::LEFT_ALT, KeyCode::END] {
        cap_ctrl.push_raw(Event::Key {
            code,
            state: KeyState::Press,
        });
    }
    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));
    wait_ipc_event(&sub, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr) if fr.reason == FocusReturnReason::Hotkey as i32
        )
    });

    // 2. Write invalid config.ctmt (syntax error on line 2): keeps previous config & surfaces typed error.
    fs::write(
        &cfg_path,
        "device_name: \"controller\"\nbroken: \"unterminated\n",
    )
    .unwrap();
    wait_ipc_event(&sub, Duration::from_secs(3), |e| {
        matches!(
            e,
            ipc_event::Kind::ConfigReloadFailed(err)
                if err.file_path == cfg_path.display().to_string()
                    && err.has_location
                    && err.line == 2
        )
    });

    let st_err = client.status().unwrap();
    let cfg_err = st_err.config.unwrap();
    assert_eq!(cfg_err.state, ConfigLoadState::Error as i32);
    assert_eq!(cfg_err.error.as_ref().unwrap().line, 2);

    // Previous valid config (2.0x speed + F12 x2 emergency) must still be active!
    client.go_peer("target").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_ctrl.push_raw(Event::PointerMotion { dx: 5, dy: 5 });
    emit_tgt.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 10, dy: 10 },
        Duration::from_secs(2),
    );
    cap_ctrl.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_ctrl.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Release,
    });
    cap_ctrl.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));
    wait_ipc_event(&sub, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusReturned(fr)
                if fr.reason == FocusReturnReason::EmergencyKeyboard as i32
        )
    });

    // 3. Atomic-rename save changing restart-required fields (`device_name`, `listen_addr`) AND `pointer.speed`.
    let tmp_path = dir.0.join("config.ctmt.atomic");
    fs::write(
        &tmp_path,
        r#"device_name: "renamed-pc"
listen_addr: "127.0.0.1:29999"
pointer: (
  speed: (
    target: 3.0
  )
)
"#,
    )
    .unwrap();
    fs::rename(&tmp_path, &cfg_path).unwrap();
    wait_ipc_event(&sub, Duration::from_secs(3), |e| {
        matches!(
            e,
            ipc_event::Kind::ConfigReloaded(ev)
                if ev.restart_required.iter().any(|f| f == "device_name")
                    && ev.restart_required.iter().any(|f| f == "listen_addr")
        )
    });

    let st_reloaded = client.status().unwrap();
    assert_eq!(st_reloaded.local_name, "controller");
    assert_eq!(st_reloaded.listen_addr, original_listen);
    let cfg_reloaded = st_reloaded.config.unwrap();
    assert_eq!(cfg_reloaded.state, ConfigLoadState::Loaded as i32);
    assert!(
        cfg_reloaded
            .restart_required
            .contains(&"device_name".to_string())
    );
    assert!(
        cfg_reloaded
            .restart_required
            .contains(&"listen_addr".to_string())
    );
    let peer_t = st_reloaded
        .peers
        .iter()
        .find(|p| p.name == "target")
        .unwrap();
    assert!((peer_t.pointer_speed_factor - 3.0).abs() < 1e-9);

    daemon_ctrl.shutdown();
    daemon_tgt.shutdown();
}

#[test]
fn p7b1_pointer_speed_save_creates_dir_updates_resets_by_fingerprint_and_watcher_consistent() {
    let dir = TempDir::new("p7b1-save");
    let mut cfg_ctrl = test_daemon_config(&dir, "controller");
    let cfg_path = dir.0.join("nested").join("cfg").join("config.ctmt");
    cfg_ctrl.config_path = Some(cfg_path.clone());
    assert!(!cfg_path.exists());

    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, _scr_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_win, _cap_win, emit_win, _scr_win) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "winbox"), 1920, 1080);
    let (mut daemon_lin, _cap_lin, _emit_lin, _scr_lin) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "linuxbox"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_win.ipc_endpoint(),
        daemon_win.local_addr(),
        None,
        true,
    );
    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_lin.ipc_endpoint(),
        daemon_lin.local_addr(),
        None,
        true,
    );

    let mut client = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    let sub = IpcClient::connect(daemon_ctrl.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();
    let win_fp = daemon_win.local_fingerprint().to_hex();

    // Runtime override first -> config.ctmt still does not exist.
    let rt_resp = client
        .set_pointer_speed("winbox", Some(2.0), false)
        .unwrap();
    assert_eq!(rt_resp.source, ConfigValueSource::Runtime as i32);
    assert!(!rt_resp.saved);
    assert!(!cfg_path.exists());

    // `--save` by fingerprint prefix creates missing directory + config.ctmt using canonical name `winbox`.
    let save_resp = client
        .set_pointer_speed(&win_fp[..10], Some(1.75), true)
        .unwrap();
    assert!(save_resp.saved);
    assert_eq!(save_resp.saved_path, cfg_path.display().to_string());
    assert_eq!(save_resp.peer_name, "winbox");
    assert!((save_resp.effective_factor - 1.75).abs() < 1e-9);
    assert_eq!(save_resp.source, ConfigValueSource::Config as i32);
    assert!(save_resp.has_config_factor);
    assert!((save_resp.config_factor - 1.75).abs() < 1e-9);
    assert!(cfg_path.exists());

    let disk_src_1 = fs::read_to_string(&cfg_path).unwrap();
    assert!(disk_src_1.contains("winbox"));
    assert!(!disk_src_1.contains(&win_fp[..10]));
    let parsed_1 = omniput_config::parse_user_config(Some(&cfg_path), &disk_src_1).unwrap();
    assert_eq!(parsed_1.pointer.speed_for("winbox"), Some(1.75));

    // Wait past watcher debounce and assert no ConfigReloadFailed event was emitted.
    thread::sleep(Duration::from_millis(150));
    while let Ok(Some(ev)) = sub.try_recv_event() {
        assert!(
            !matches!(ev.kind, Some(ipc_event::Kind::ConfigReloadFailed(_))),
            "unexpected reload error after --save: {ev:?}"
        );
    }

    // Running daemon reports source `config` and applies 1.75x in capture.
    let st1 = client.status().unwrap();
    let cfg_st1 = st1.config.unwrap();
    assert!(cfg_st1.file_exists);
    assert_eq!(cfg_st1.state, ConfigLoadState::Loaded as i32);
    let win_st1 = st1.peers.iter().find(|p| p.name == "winbox").unwrap();
    assert!((win_st1.pointer_speed_factor - 1.75).abs() < 1e-9);
    assert_eq!(
        win_st1.pointer_speed_source,
        ConfigValueSource::Config as i32
    );

    client.go_peer("winbox").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_ctrl.push_raw(Event::PointerMotion { dx: 4, dy: -4 });
    emit_win.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 7, dy: -7 },
        Duration::from_secs(2),
    );

    // Save a second PC and update the first in the existing file.
    client
        .set_pointer_speed("linuxbox", Some(0.85), true)
        .unwrap();
    client
        .set_pointer_speed("winbox", Some(1.25), true)
        .unwrap();
    let disk_src_2 = fs::read_to_string(&cfg_path).unwrap();
    let parsed_2 = omniput_config::parse_user_config(Some(&cfg_path), &disk_src_2).unwrap();
    assert_eq!(parsed_2.pointer.speed_for("winbox"), Some(1.25));
    assert_eq!(parsed_2.pointer.speed_for("linuxbox"), Some(0.85));

    // `reset --save` removes linuxbox while keeping winbox.
    let reset_lin = client.set_pointer_speed("linuxbox", None, true).unwrap();
    assert!(reset_lin.saved);
    assert!((reset_lin.effective_factor - 1.0).abs() < 1e-9);
    assert_eq!(reset_lin.source, ConfigValueSource::Default as i32);
    assert!(!reset_lin.has_config_factor);

    let disk_src_3 = fs::read_to_string(&cfg_path).unwrap();
    let parsed_3 = omniput_config::parse_user_config(Some(&cfg_path), &disk_src_3).unwrap();
    assert_eq!(parsed_3.pointer.speed_for("winbox"), Some(1.25));
    assert_eq!(parsed_3.pointer.speed_for("linuxbox"), None);

    // `reset --save` on the last PC removes the empty `pointer`/`speed` sections too.
    let reset_win = client.set_pointer_speed("winbox", None, true).unwrap();
    assert!(reset_win.saved);
    assert!((reset_win.effective_factor - 1.0).abs() < 1e-9);
    assert_eq!(reset_win.source, ConfigValueSource::Default as i32);
    let disk_src_4 = fs::read_to_string(&cfg_path).unwrap();
    assert!(
        !disk_src_4.contains("pointer") && !disk_src_4.contains("speed"),
        "expected empty pointer/speed sections to be removed, got:\n{disk_src_4}"
    );
    let parsed_4 = omniput_config::parse_user_config(Some(&cfg_path), &disk_src_4).unwrap();
    assert!(parsed_4.pointer.speed.is_empty());

    thread::sleep(Duration::from_millis(150));
    while let Ok(Some(ev)) = sub.try_recv_event() {
        assert!(
            !matches!(ev.kind, Some(ipc_event::Kind::ConfigReloadFailed(_))),
            "unexpected reload error after reset --save: {ev:?}"
        );
    }

    let st_final = client.status().unwrap();
    assert_eq!(
        st_final.config.unwrap().state,
        ConfigLoadState::Loaded as i32
    );
    let win_final = st_final.peers.iter().find(|p| p.name == "winbox").unwrap();
    assert!((win_final.pointer_speed_factor - 1.0).abs() < 1e-9);
    assert_eq!(
        win_final.pointer_speed_source,
        ConfigValueSource::Default as i32
    );

    daemon_ctrl.shutdown();
    daemon_win.shutdown();
    daemon_lin.shutdown();
}

#[test]
fn p7b1_pointer_speed_save_without_config_path_and_invalid_errors_change_nothing() {
    let dir = TempDir::new("p7b1-save-err");
    let mut cfg_no_path = test_daemon_config(&dir, "no_path_ctrl");
    cfg_no_path.config_path = None;

    let (mut daemon_no_path, _cap_np, _emit_np, _scr_np) =
        spawn_test_daemon_screen(cfg_no_path, 1920, 1080);
    let (mut daemon_tgt, _cap_tgt, _emit_tgt, _scr_tgt) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "winbox"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_no_path.ipc_endpoint(),
        daemon_tgt.ipc_endpoint(),
        daemon_tgt.local_addr(),
        None,
        true,
    );

    let mut client_np = IpcClient::connect(daemon_no_path.ipc_endpoint()).unwrap();
    client_np
        .set_pointer_speed("winbox", Some(1.8), false)
        .unwrap();

    // No config path -> typed ConfigPathUnavailable error, existing runtime override stays untouched.
    assert!(matches!(
        client_np.set_pointer_speed("winbox", Some(1.4), true),
        Err(omniput_ipc::IpcError::ConfigPathUnavailable { .. })
    ));
    assert!(matches!(
        client_np.set_pointer_speed("winbox", None, true),
        Err(omniput_ipc::IpcError::ConfigPathUnavailable { .. })
    ));
    let st_np = client_np.status().unwrap();
    let win_np = st_np.peers.iter().find(|p| p.name == "winbox").unwrap();
    assert!((win_np.pointer_speed_factor - 1.8).abs() < 1e-9);
    assert_eq!(
        win_np.pointer_speed_source,
        ConfigValueSource::Runtime as i32
    );
    daemon_no_path.shutdown();

    // Daemon with a config_path: invalid factor and invalid on-disk config must never write or overwrite.
    let cfg_with_path = test_daemon_config(&dir, "path_ctrl");
    let cfg_path = cfg_with_path.config_path.clone().unwrap();
    let initial_src =
        "device_name: \"path_ctrl\"\npointer: (\n  speed: (\n    winbox: 1.4\n  )\n)\n";
    fs::write(&cfg_path, initial_src).unwrap();

    let (mut daemon_p, _cap_p, _emit_p, _scr_p) =
        spawn_test_daemon_screen(cfg_with_path, 1920, 1080);
    pair_daemons_via_ipc(
        daemon_p.ipc_endpoint(),
        daemon_tgt.ipc_endpoint(),
        daemon_tgt.local_addr(),
        None,
        true,
    );

    let mut client_p = IpcClient::connect(daemon_p.ipc_endpoint()).unwrap();
    assert!(
        client_p
            .set_pointer_speed("winbox", Some(0.0), true)
            .is_err()
    );
    assert!(
        client_p
            .set_pointer_speed("winbox", Some(25.0), true)
            .is_err()
    );
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), initial_src);

    // Broken file on disk -> ConfigInvalid typed error, broken file not overwritten.
    let broken_src = "broken: \"unterminated\n";
    fs::write(&cfg_path, broken_src).unwrap();
    assert!(matches!(
        client_p.set_pointer_speed("winbox", Some(1.6), true),
        Err(omniput_ipc::IpcError::ConfigInvalid { .. })
    ));
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), broken_src);

    daemon_p.shutdown();
    daemon_tgt.shutdown();
}

#[test]
fn p7d_layered_config_startup_missing_base_and_merge_save_reset_fallback_status() {
    let dir = TempDir::new("p7d_save_fallback");
    let base1_path = dir.0.join("base1.ctmt");
    let base2_path = dir.0.join("base2.ctmt");
    let top_path = dir.0.join("config.ctmt");
    let missing_base = dir.0.join("does-not-exist-base.ctmt");

    // 1. Missing base file at startup must return a clear error naming the missing file.
    let err = DaemonConfig::load(
        vec![missing_base.clone()],
        Some(top_path.clone()),
        Some(dir.0.join("ctrl.state.ctmt")),
        Some(dir.0.join("ctrl.trust.ctmt")),
        Some(IpcEndpoint::from_path(dir.0.join("ipc").join("err.sock"))),
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("does-not-exist-base.ctmt"),
        "expected missing base path in error: {err}"
    );

    // 2. Populate base1 + base2 and top (top has custom emergency.key while leaving count unset).
    let base1_src = concat!(
        "// base1 read-only\n",
        "emergency: (\n",
        "  key: F11\n",
        "  count: 5\n",
        ")\n",
        "pointer: (\n",
        "  speed: (\n",
        "    winbox: 1.2\n",
        "    laptop: 0.8\n",
        "  )\n",
        ")\n",
    );
    let base2_src = concat!(
        "// base2 read-only\n",
        "pointer: (\n",
        "  speed: (\n",
        "    winbox: 1.4\n",
        "  )\n",
        ")\n",
        "hotkeys: (\n",
        "  switch_up: (F13)\n",
        ")\n",
    );
    let top_src = "emergency: (\n  key: F12\n)\n";
    fs::write(&base1_path, base1_src).unwrap();
    fs::write(&base2_path, base2_src).unwrap();
    fs::write(&top_path, top_src).unwrap();

    let mut cfg_ctrl = DaemonConfig::load(
        vec![base1_path.clone(), base2_path.clone()],
        Some(top_path.clone()),
        Some(dir.0.join("ctrl.state.ctmt")),
        Some(dir.0.join("ctrl.trust.ctmt")),
        Some(IpcEndpoint::from_path(dir.0.join("ipc").join("ctrl.sock"))),
        Some("controller".to_string()),
        Some("127.0.0.1:0".parse().unwrap()),
    )
    .unwrap();
    cfg_ctrl.enable_mdns = false;
    cfg_ctrl.net.timing = fast_timing();
    cfg_ctrl.idle_dispatch_step = Duration::from_millis(15);
    cfg_ctrl.grab_dispatch_step = Duration::from_millis(15);

    let (mut daemon_ctrl, _cap_ctrl, _emit_ctrl, _scr_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_win, _cap_win, _emit_win, _scr_win) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "winbox"), 1920, 1080);
    let (mut daemon_lap, _cap_lap, _emit_lap, _scr_lap) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "laptop"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_win.ipc_endpoint(),
        daemon_win.local_addr(),
        None,
        true,
    );
    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_lap.ipc_endpoint(),
        daemon_lap.local_addr(),
        None,
        true,
    );

    let mut client = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();

    // 3. Initial `status` reports base layers and exact per-field / per-peer sources.
    let st0 = client.status().unwrap();
    let cfg0 = st0.config.as_ref().unwrap();
    assert_eq!(cfg0.base_layers.len(), 2);
    assert_eq!(
        cfg0.base_layers[0].file_path,
        base1_path.display().to_string()
    );
    assert_eq!(
        cfg0.base_layers[1].file_path,
        base2_path.display().to_string()
    );

    let find_eff = |k: &str| {
        cfg0.effective_values
            .iter()
            .find(|e| e.key == k)
            .unwrap_or_else(|| panic!("missing effective value `{k}`"))
    };
    assert_eq!(
        find_eff("device_name").source,
        ConfigValueSource::Runtime as i32
    );
    assert_eq!(find_eff("emergency.key").value, "F12");
    assert_eq!(
        find_eff("emergency.key").source,
        ConfigValueSource::Config as i32
    );
    assert_eq!(find_eff("emergency.count").value, "5");
    assert_eq!(
        find_eff("emergency.count").source,
        ConfigValueSource::Base as i32
    );
    assert_eq!(
        find_eff("emergency.count").source_file,
        base1_path.display().to_string()
    );
    assert_eq!(find_eff("hotkeys.switch_up").value, "(F13)");
    assert_eq!(
        find_eff("hotkeys.switch_up").source,
        ConfigValueSource::Base as i32
    );
    assert_eq!(
        find_eff("hotkeys.switch_up").source_file,
        base2_path.display().to_string()
    );

    let win0 = st0.peers.iter().find(|p| p.name == "winbox").unwrap();
    assert!((win0.pointer_speed_factor - 1.4).abs() < 1e-9);
    assert_eq!(win0.pointer_speed_source, ConfigValueSource::Base as i32);
    assert_eq!(
        win0.pointer_speed_source_file,
        base2_path.display().to_string()
    );
    let lap0 = st0.peers.iter().find(|p| p.name == "laptop").unwrap();
    assert!((lap0.pointer_speed_factor - 0.8).abs() < 1e-9);
    assert_eq!(lap0.pointer_speed_source, ConfigValueSource::Base as i32);
    assert_eq!(
        lap0.pointer_speed_source_file,
        base1_path.display().to_string()
    );

    // 4. `--save` writes ONLY the top layer, preserving base files byte-for-byte
    //    and NOT materializing base/default fields like `emergency.count` into top.
    let save_resp = client
        .set_pointer_speed("winbox", Some(1.75), true)
        .unwrap();
    assert!((save_resp.effective_factor - 1.75).abs() < 1e-9);
    assert_eq!(save_resp.source, ConfigValueSource::Config as i32);
    assert_eq!(save_resp.source_file, top_path.display().to_string());
    assert_eq!(fs::read_to_string(&base1_path).unwrap(), base1_src);
    assert_eq!(fs::read_to_string(&base2_path).unwrap(), base2_src);

    let top_after_save = omniput_config::parse_partial_user_config(
        Some(&top_path),
        &fs::read_to_string(&top_path).unwrap(),
    )
    .unwrap();
    assert_eq!(
        top_after_save.emergency.as_ref().and_then(|e| e.count),
        None,
        "saving top layer must not materialize unset emergency.count"
    );
    assert_eq!(
        top_after_save
            .pointer
            .as_ref()
            .and_then(|p| p.speed.get("winbox").copied()),
        Some(1.75)
    );

    // 5. `reset --save` removes `winbox` from the top layer and falls back to base2 (1.4x).
    let reset_resp = client.set_pointer_speed("winbox", None, true).unwrap();
    assert!((reset_resp.effective_factor - 1.4).abs() < 1e-9);
    assert_eq!(reset_resp.source, ConfigValueSource::Base as i32);
    assert_eq!(reset_resp.source_file, base2_path.display().to_string());
    assert!(reset_resp.has_config_factor);
    assert!((reset_resp.config_factor - 1.4).abs() < 1e-9);
    assert_eq!(fs::read_to_string(&base1_path).unwrap(), base1_src);
    assert_eq!(fs::read_to_string(&base2_path).unwrap(), base2_src);

    let top_after_reset = omniput_config::parse_partial_user_config(
        Some(&top_path),
        &fs::read_to_string(&top_path).unwrap(),
    )
    .unwrap();
    assert!(top_after_reset.pointer.is_none());
    assert_eq!(
        top_after_reset.emergency.as_ref().and_then(|e| e.key),
        Some(omniput_config::KeyName(KeyCode::F12))
    );

    let st1 = client.status().unwrap();
    let win1 = st1.peers.iter().find(|p| p.name == "winbox").unwrap();
    assert!((win1.pointer_speed_factor - 1.4).abs() < 1e-9);
    assert_eq!(win1.pointer_speed_source, ConfigValueSource::Base as i32);
    assert_eq!(
        win1.pointer_speed_source_file,
        base2_path.display().to_string()
    );

    daemon_ctrl.shutdown();
    daemon_win.shutdown();
    daemon_lap.shutdown();
}

#[test]
fn p7d_hot_reload_watches_base_and_top_layers_and_keeps_previous_on_invalid_base() {
    let dir = TempDir::new("p7d_watch_layers");
    let base_path = dir.0.join("base.ctmt");
    let top_path = dir.0.join("config.ctmt");

    fs::write(
        &base_path,
        "emergency: (\n  key: F12\n  count: 2\n)\npointer: (\n  speed: (\n    target: 1.5\n  )\n)\n",
    )
    .unwrap();
    fs::write(
        &top_path,
        "pointer: (\n  speed: (\n    other: 0.75\n  )\n)\n",
    )
    .unwrap();

    let mut cfg_ctrl = DaemonConfig::load(
        vec![base_path.clone()],
        Some(top_path.clone()),
        Some(dir.0.join("ctrl.state.ctmt")),
        Some(dir.0.join("ctrl.trust.ctmt")),
        Some(IpcEndpoint::from_path(dir.0.join("ipc").join("ctrl.sock"))),
        Some("controller".to_string()),
        Some("127.0.0.1:0".parse().unwrap()),
    )
    .unwrap();
    cfg_ctrl.enable_mdns = false;
    cfg_ctrl.net.timing = fast_timing();
    cfg_ctrl.idle_dispatch_step = Duration::from_millis(15);
    cfg_ctrl.grab_dispatch_step = Duration::from_millis(15);

    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, _scr_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_tgt, _cap_tgt, emit_tgt, _scr_tgt) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "target"), 1920, 1080);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_tgt.ipc_endpoint(),
        daemon_tgt.local_addr(),
        None,
        true,
    );

    let sub = IpcClient::connect(daemon_ctrl.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();
    let mut client = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();

    // Wait until watcher settles before editing.
    std::thread::sleep(Duration::from_millis(80));

    // 1. Edit base file -> hot reload updates target speed from 1.5x to 2.0x.
    let base_tmp = dir.0.join("base.ctmt.tmp");
    fs::write(
        &base_tmp,
        "emergency: (\n  key: F12\n  count: 2\n)\npointer: (\n  speed: (\n    target: 2.0\n  )\n)\n",
    )
    .unwrap();
    fs::rename(&base_tmp, &base_path).unwrap();

    let ev1 = wait_ipc_event(&sub, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::ConfigReloaded(_))
    });
    assert!(matches!(ev1, ipc_event::Kind::ConfigReloaded(_)));

    let st1 = client.status().unwrap();
    let tgt1 = st1.peers.iter().find(|p| p.name == "target").unwrap();
    assert!((tgt1.pointer_speed_factor - 2.0).abs() < 1e-9);
    assert_eq!(tgt1.pointer_speed_source, ConfigValueSource::Base as i32);
    assert_eq!(
        tgt1.pointer_speed_source_file,
        base_path.display().to_string()
    );

    // 2. Write invalid syntax on line 2 of base file -> keeps previous 2.0x + F12 x2
    //    and reports exact base file + line 2 in event and status.
    fs::write(&base_path, "pointer: (\n  speed: \"unterminated\n)\n").unwrap();

    let ev_err = wait_ipc_event(&sub, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::ConfigReloadFailed(_))
    });
    let ipc_event::Kind::ConfigReloadFailed(fail) = ev_err else {
        panic!("expected ConfigReloadFailed");
    };
    assert_eq!(fail.file_path, base_path.display().to_string());
    assert!(fail.has_location);
    assert_eq!(fail.line, 2);

    let st_err = client.status().unwrap();
    let cfg_err = st_err.config.unwrap();
    assert_eq!(cfg_err.state, ConfigLoadState::Error as i32);
    let err_info = cfg_err.error.unwrap();
    assert_eq!(err_info.file_path, base_path.display().to_string());
    assert!(err_info.has_location);
    assert_eq!(err_info.line, 2);

    // Previous 2.0x speed from base and F12 x2 emergency must still work in capture.
    client.go_peer("target").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_ctrl.push_raw(Event::PointerMotion { dx: 5, dy: 5 });
    emit_tgt.wait_for_event(
        |e| *e == Event::PointerMotion { dx: 10, dy: 10 },
        Duration::from_secs(2),
    );
    cap_ctrl.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_ctrl.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Release,
    });
    cap_ctrl.push_raw(Event::Key {
        code: KeyCode::F12,
        state: KeyState::Press,
    });
    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));

    // 3. Fix base file, then override `target` speed in top file -> top wins (`Config`).
    fs::write(
        &base_path,
        "emergency: (\n  key: F12\n  count: 2\n)\npointer: (\n  speed: (\n    target: 2.0\n  )\n)\n",
    )
    .unwrap();
    let _ = wait_ipc_event(&sub, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::ConfigReloaded(_))
    });

    let top_tmp = dir.0.join("config.ctmt.tmp");
    fs::write(
        &top_tmp,
        "pointer: (\n  speed: (\n    target: 3.0\n  )\n)\n",
    )
    .unwrap();
    fs::rename(&top_tmp, &top_path).unwrap();

    let _ = wait_ipc_event(&sub, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::ConfigReloaded(_))
    });
    let st_top = client.status().unwrap();
    assert_eq!(st_top.config.unwrap().state, ConfigLoadState::Loaded as i32);
    let tgt_top = st_top.peers.iter().find(|p| p.name == "target").unwrap();
    assert!((tgt_top.pointer_speed_factor - 3.0).abs() < 1e-9);
    assert_eq!(
        tgt_top.pointer_speed_source,
        ConfigValueSource::Config as i32
    );

    drop(sub);
    daemon_ctrl.shutdown();
    daemon_tgt.shutdown();
}

fn attach_fatal_watcher(cfg: &mut DaemonConfig) -> Arc<(Mutex<Option<String>>, Condvar)> {
    let slot = Arc::new((Mutex::new(None), Condvar::new()));
    let slot_c = Arc::clone(&slot);
    cfg.on_fatal = Some(Arc::new(move |msg: &str| {
        let (lock, cv) = &*slot_c;
        *lock.lock().unwrap() = Some(msg.to_string());
        cv.notify_all();
    }));
    slot
}

fn wait_fatal_watcher(slot: &(Mutex<Option<String>>, Condvar), timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut guard = slot.0.lock().unwrap();
    while guard.is_none() {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for fatal notification");
        let (next, _) = slot.1.wait_timeout(guard, rem).unwrap();
        guard = next;
    }
    guard.clone().unwrap()
}

#[track_caller]
fn wait_peer_connected_state(
    client: &mut IpcClient,
    peer_name: &str,
    expected: bool,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(st) = client.status()
            && st
                .peers
                .iter()
                .find(|p| p.name == peer_name)
                .is_some_and(|p| p.connected == expected)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for peer `{peer_name}` connected={expected}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn p8b_fatal_capture_and_emit_errors_shut_down_cleanly_with_center_release() {
    let dir = TempDir::new("p8b-fatal");

    // 1. Fatal error from `dispatch_raw` while grabbed: releases grab centered,
    //    notifies `on_fatal` quickly without busy looping, and `shutdown()` removes
    //    IPC endpoint and sends `Disconnect(Shutdown)` to peers.
    let mut cfg_ctrl = test_daemon_config(&dir, "ctrl");
    let fatal_ctrl = attach_fatal_watcher(&mut cfg_ctrl);
    #[cfg(unix)]
    let ctrl_sock_path = cfg_ctrl.ipc_endpoint.as_path().to_path_buf();

    let cfg_tgt = test_daemon_config(&dir, "tgt");
    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, screen_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_tgt, cap_tgt, _emit_tgt) = spawn_test_daemon(cfg_tgt);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_tgt.ipc_endpoint(),
        daemon_tgt.local_addr(),
        None,
        true,
    );

    let mut client_ctrl = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    let mut client_tgt = IpcClient::connect(daemon_tgt.ipc_endpoint()).unwrap();
    wait_peer_connected_state(&mut client_ctrl, "tgt", true, Duration::from_secs(2));
    wait_peer_connected_state(&mut client_tgt, "ctrl", true, Duration::from_secs(2));

    client_ctrl.go_peer("tgt").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_tgt.wait_controlled(true, Duration::from_secs(2));

    let placements_before = screen_ctrl.placements.lock().unwrap().len();
    cap_ctrl.push_raw_error(FakeError("fatal: wayland connection lost".into()));

    let fatal_msg = wait_fatal_watcher(&fatal_ctrl, Duration::from_secs(2));
    assert!(!fatal_msg.is_empty());
    assert!(daemon_ctrl.is_fatal());
    assert!(daemon_ctrl.fatal_error().is_some());

    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));
    let placements = screen_ctrl.placements.lock().unwrap();
    let last = placements
        .last()
        .expect("expected centered release placement");
    assert!(placements.len() > placements_before);
    assert!(last.is_release);
    assert!(last.centered);
    drop(placements);

    daemon_ctrl.shutdown();
    #[cfg(unix)]
    assert!(
        !ctrl_sock_path.exists(),
        "IPC socket should be removed by clean shutdown"
    );
    wait_peer_connected_state(&mut client_tgt, "ctrl", false, Duration::from_secs(2));
    daemon_tgt.shutdown();

    // 2. Fatal error from `dispatch_idle` triggers fatal shutdown immediately without spinning.
    let mut cfg_idle = test_daemon_config(&dir, "idle-fatal");
    let fatal_idle = attach_fatal_watcher(&mut cfg_idle);
    let (mut daemon_idle, cap_idle, _) = spawn_test_daemon(cfg_idle);
    let calls_before = cap_idle.idle_calls.load(Ordering::Acquire);
    cap_idle.push_idle_error(FakeError("fatal: wayland EOF".into()));
    let _ = wait_fatal_watcher(&fatal_idle, Duration::from_secs(2));
    assert!(daemon_idle.is_fatal());
    assert!(
        cap_idle.idle_calls.load(Ordering::Acquire) <= calls_before + 3,
        "fatal capture error spun instead of terminating"
    );
    daemon_idle.shutdown();

    // 3. Fatal error from `EmitBackend::emit` triggers fatal shutdown cleanly.
    let mut cfg_a = test_daemon_config(&dir, "emit-src");
    let _fatal_a = attach_fatal_watcher(&mut cfg_a);
    let mut cfg_b = test_daemon_config(&dir, "emit-dst");
    let fatal_b = attach_fatal_watcher(&mut cfg_b);
    let (mut daemon_a, cap_a, _) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );
    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a.go_peer("emit-dst").unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));

    emit_b.next_fatal.store(true, Ordering::Release);
    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    });

    let _ = wait_fatal_watcher(&fatal_b, Duration::from_secs(2));
    assert!(daemon_b.is_fatal());
    daemon_b.shutdown();
    daemon_a.shutdown();
}

#[test]
fn p8b_transient_capture_error_waits_idle_step_without_dying_or_spinning() {
    let dir = TempDir::new("p8b-transient");
    let mut cfg = test_daemon_config(&dir, "transient");
    cfg.idle_dispatch_step = Duration::from_millis(20);
    let fatal = attach_fatal_watcher(&mut cfg);
    let (mut daemon, cap, _) = spawn_test_daemon(cfg);

    let start = Instant::now();
    let base_calls = cap.idle_calls.load(Ordering::Acquire);
    for _ in 0..4 {
        cap.push_idle_error(FakeError("transient: temporary glitch".into()));
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if cap.idle_errors.lock().unwrap().is_empty()
            && cap.idle_calls.load(Ordering::Acquire) >= base_calls + 5
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for transient retries"
        );
        thread::sleep(Duration::from_millis(5));
    }

    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(60),
        "transient errors must wait at least idle_step per error without busy spinning (elapsed {elapsed:?})"
    );
    assert!(fatal.0.lock().unwrap().is_none());
    assert!(!daemon.is_fatal());

    let mut client = IpcClient::connect(daemon.ipc_endpoint()).unwrap();
    assert!(client.status().is_ok());

    daemon.shutdown();
}

#[test]
fn p8b_liveness_loss_prevents_regrab_reconnects_after_cutoff_and_never_reconnects_removed() {
    let dir = TempDir::new("p8b-liveness-reconnect");
    let clock_a = Arc::new(ManualClock::new());
    let clock_b = Arc::new(ManualClock::new());

    let mut cfg_a = test_daemon_config(&dir, "alpha");
    cfg_a.clock = clock_a.clone();
    cfg_a.net.timing.liveness_timeout = Duration::from_millis(250);
    cfg_a.net.timing.keepalive_interval = Duration::from_millis(80);
    cfg_a.net.timing.reliable_retransmit_interval = Duration::from_millis(40);
    let (mut daemon_a, cap_a, _) = spawn_test_daemon(cfg_a);

    let trust_b_path = dir.0.join("beta.trust.ctmt");
    let trust_b = TrustStore::load_or_create(trust_b_path.clone(), "beta").unwrap();
    let mut net_cfg_b = NetConfig::loopback("beta");
    net_cfg_b.timing = fast_timing();
    let (mut node_b, rx_b) = NetNode::bind_with_clock(net_cfg_b, trust_b, clock_b.clone()).unwrap();

    // Forward UDP datagrams between daemon_a and node_b through a controllable proxy so we can
    // blackhole Disconnect(Shutdown) packets to trigger genuine PeerLivenessLost and swap in a
    // fresh NetNode on a clean ephemeral port.
    let proxy_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    proxy_sock
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let proxy_addr = proxy_sock.local_addr().unwrap();
    let addr_a = daemon_a.local_addr();
    let target_b = Arc::new(Mutex::new(node_b.local_addr()));
    let drop_proxy = Arc::new(Mutex::new(false));
    let stop_proxy = Arc::new(AtomicBool::new(false));

    let target_b_c = Arc::clone(&target_b);
    let drop_c = Arc::clone(&drop_proxy);
    let stop_c = Arc::clone(&stop_proxy);
    let proxy_handle = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !stop_c.load(Ordering::Acquire) {
            match proxy_sock.recv_from(&mut buf) {
                Ok((n, src)) => {
                    let drop_guard = drop_c.lock().unwrap();
                    if *drop_guard {
                        continue;
                    }
                    let cur_b = *target_b_c.lock().unwrap();
                    let dst = if src == addr_a { cur_b } else { addr_a };
                    let _ = proxy_sock.send_to(&buf[..n], dst);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });

    // Pair daemon_a <-> node_b through the proxy.
    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();
    node_b.open_default_pairing_window();
    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    let daemon_response::Result::StartPairing(start_resp) = client_a
        .request(client_message::Kind::StartPairing(StartPairingRequest {
            target: proxy_addr.to_string(),
        }))
        .unwrap()
    else {
        panic!("expected StartPairingResponse");
    };
    let (id_a, code_a) = wait_ipc_pairing_req(&sub_a, Duration::from_secs(3));
    assert_eq!(id_a, start_resp.pairing_id);

    let deadline = Instant::now() + Duration::from_secs(3);
    let id_b = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for node_b PairingRequested"
        );
        if let NetEvent::PairingRequested { id, code, .. } = rx_b.recv_timeout(rem).unwrap() {
            assert_eq!(code, code_a);
            break id;
        }
    };
    client_a
        .request(client_message::Kind::RespondPairing(
            RespondPairingRequest {
                pairing_id: id_a,
                accept: true,
            },
        ))
        .unwrap();
    node_b.respond_pairing(id_b, true).unwrap();
    wait_peer_connected_state(&mut client_a, "beta", true, Duration::from_secs(3));
    let fp_a = daemon_a.local_fingerprint();
    let b_conn_dl = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = b_conn_dl.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for node_b PeerConnected before proxy cutoff"
        );
        if matches!(
            rx_b.recv_timeout(rem).unwrap(),
            NetEvent::PeerConnected { peer, .. } if peer == fp_a
        ) {
            break;
        }
    }

    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "alpha".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "beta".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    // Blackhole packets before shutting down node_b so daemon_a hits PeerLivenessLost.
    *drop_proxy.lock().unwrap() = true;
    node_b.shutdown();

    // Advance clock_a and wait for the `liveness lost` IPC event. If a pre-cutoff
    // kernel-buffered packet was read right after the first clock advance, one extra
    // advance with zero senders alive guarantees liveness_timeout elapses.
    let liveness_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        clock_a.advance(Duration::from_millis(400));
        daemon_a.notify_clock_advanced();
        let step_deadline = (Instant::now() + Duration::from_millis(200)).min(liveness_deadline);
        let mut got_liveness_lost = false;
        while Instant::now() < step_deadline {
            let rem = step_deadline.saturating_duration_since(Instant::now());
            if let Some(ev) = sub_a.recv_event_timeout(rem).unwrap()
                && let Some(ipc_event::Kind::PeerChanged(pc)) = ev.kind
                && pc.peer_name == "beta"
                && !pc.connected
                && pc.reason == "liveness lost"
            {
                got_liveness_lost = true;
                break;
            }
        }
        if got_liveness_lost {
            break;
        }
        assert!(
            Instant::now() < liveness_deadline,
            "timed out waiting for peer `beta` PeerChanged(connected=false, liveness lost)"
        );
    }
    wait_peer_connected_state(&mut client_a, "beta", false, Duration::from_secs(2));

    // Must refuse to grab onto the dead peer (both via IPC `go` and via edge hit).
    assert!(client_a.go_peer("beta").is_err());
    cap_a.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.5,
        output_id: 1,
    }));
    thread::sleep(Duration::from_millis(50));
    assert!(!cap_a.is_grabbed());

    // Advance well past the old ~3.8s retry cutoff without node_b running.
    for _ in 0..8 {
        clock_a.advance(RECONNECT_MAX_DELAY);
        daemon_a.notify_clock_advanced();
        thread::sleep(Duration::from_millis(15));
    }

    // Bring node_b back on persisted identity and un-blackhole -> daemon_a reconnects indefinitely.
    let trust_b2 = TrustStore::load_or_create(trust_b_path.clone(), "beta").unwrap();
    let mut net_cfg_b2 = NetConfig::loopback("beta");
    net_cfg_b2.timing = fast_timing();
    let (mut node_b2, _rx_b2) =
        NetNode::bind_with_clock(net_cfg_b2, trust_b2, clock_b.clone()).unwrap();
    *target_b.lock().unwrap() = node_b2.local_addr();
    *drop_proxy.lock().unwrap() = false;

    let reconn_deadline = Instant::now() + Duration::from_secs(8);
    let mut reconn_iters = 0u32;
    loop {
        reconn_iters += 1;
        clock_a.advance(RECONNECT_MAX_DELAY);
        daemon_a.notify_clock_advanced();
        let step_deadline = (Instant::now() + Duration::from_millis(1500)).min(reconn_deadline);
        let mut reconnected = false;
        while Instant::now() < step_deadline {
            let rem = step_deadline.saturating_duration_since(Instant::now());
            if let Some(ev) = sub_a.recv_event_timeout(rem).unwrap()
                && let Some(ipc_event::Kind::PeerChanged(pc)) = ev.kind
                && pc.peer_name == "beta"
                && pc.connected
            {
                reconnected = true;
                break;
            }
        }
        if reconnected {
            break;
        }
        if Instant::now() >= reconn_deadline {
            let status = client_a.status();
            let list = client_a.list_peers();
            panic!(
                "timed out waiting for peer `beta` PeerChanged(connected=true) after cutoff (iters={reconn_iters}, status={status:?}, list={list:?})"
            );
        }
    }
    wait_peer_connected_state(&mut client_a, "beta", true, Duration::from_secs(2));

    // Removing a member stops any future reconnection even if it returns at the old proxy address.
    client_a
        .request(client_message::Kind::RemovePeer(RemovePeerRequest {
            target: "beta".into(),
        }))
        .unwrap();
    assert!(client_a.status().unwrap().peers.is_empty());
    *drop_proxy.lock().unwrap() = true;
    node_b2.shutdown();

    let trust_b3 = TrustStore::load_or_create(trust_b_path, "beta").unwrap();
    let mut net_cfg_b3 = NetConfig::loopback("beta");
    net_cfg_b3.timing = fast_timing();
    let (mut node_b3, rx_b3) = NetNode::bind_with_clock(net_cfg_b3, trust_b3, clock_b).unwrap();
    *target_b.lock().unwrap() = node_b3.local_addr();
    *drop_proxy.lock().unwrap() = false;

    for _ in 0..4 {
        clock_a.advance(RECONNECT_MAX_DELAY);
        daemon_a.notify_clock_advanced();
        thread::sleep(Duration::from_millis(20));
    }
    while let Ok(ev) = rx_b3.try_recv() {
        assert!(
            !matches!(ev, NetEvent::PeerConnected { .. }),
            "removed peer must never be reconnected"
        );
    }
    assert!(client_a.status().unwrap().peers.is_empty());

    drop(sub_a);
    stop_proxy.store(true, Ordering::Release);
    let _ = proxy_handle.join();
    node_b3.shutdown();
    daemon_a.shutdown();
}

#[test]
fn p8b_resume_clock_jump_releases_grab_exits_controlled_and_reconnects() {
    let dir = TempDir::new("p8b-resume");
    let clock_ctrl = Arc::new(ManualClock::new());
    let clock_tgt = Arc::new(ManualClock::new());

    let mut cfg_ctrl = test_daemon_config(&dir, "ctrl");
    cfg_ctrl.clock = clock_ctrl.clone();
    let mut cfg_tgt = test_daemon_config(&dir, "tgt");
    cfg_tgt.clock = clock_tgt.clone();

    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, screen_ctrl) =
        spawn_test_daemon_screen(cfg_ctrl, 1920, 1080);
    let (mut daemon_tgt, cap_tgt, emit_tgt) = spawn_test_daemon(cfg_tgt);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_tgt.ipc_endpoint(),
        daemon_tgt.local_addr(),
        None,
        true,
    );

    let mut client_ctrl = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    wait_peer_connected_state(&mut client_ctrl, "tgt", true, Duration::from_secs(2));

    // 1. Suspend jump on controller while grabbing releases grab centered and reconnects.
    client_ctrl.go_peer("tgt").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_tgt.wait_controlled(true, Duration::from_secs(2));

    clock_ctrl.advance_suspend(Duration::from_secs(5));
    daemon_ctrl.notify_clock_advanced();

    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));
    {
        let placements = screen_ctrl.placements.lock().unwrap();
        let last = placements
            .last()
            .expect("expected centered release placement");
        assert!(last.is_release);
        assert!(last.centered);
    }
    wait_peer_connected_state(&mut client_ctrl, "tgt", true, Duration::from_secs(3));

    // 2. Suspend jump on controlled target exits controlled mode with release_all and reconnects.
    client_ctrl.go_peer("tgt").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_tgt.wait_controlled(true, Duration::from_secs(2));
    let release_before = emit_tgt.release_all_count.load(Ordering::Acquire);

    clock_tgt.advance_suspend(Duration::from_secs(5));
    daemon_tgt.notify_clock_advanced();

    cap_tgt.wait_controlled(false, Duration::from_secs(2));
    emit_tgt.wait_release_all_at_least(release_before + 1, Duration::from_secs(2));
    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));
    wait_peer_connected_state(&mut client_ctrl, "tgt", true, Duration::from_secs(3));

    daemon_ctrl.shutdown();
    daemon_tgt.shutdown();
}

#[test]
fn p8b_hotkey_detector_resets_on_grab_entry() {
    let dir = TempDir::new("p8b-hotkey-reset");
    let mut cfg_a = test_daemon_config(&dir, "laptop");
    cfg_a.max_grab = None;
    let cfg_b = test_daemon_config(&dir, "winbox");

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    client_a
        .request(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: "laptop".into(),
            relation: LayoutRelation::LeftOf as i32,
            anchor: "winbox".into(),
        }))
        .unwrap();
    cap_a.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    // Enter grab via ungrabbed hotkey (Super+Alt+Right), leaving modifiers unreleased
    // across grab entry (simulating Windows pre-grab modifiers releasing locally).
    for code in [KeyCode::LEFT_META, KeyCode::LEFT_ALT, KeyCode::RIGHT] {
        cap_a.push_idle(IdleEvent::Key(Event::Key {
            code,
            state: KeyState::Press,
        }));
    }
    cap_a.wait_grabbed(true, Duration::from_secs(2));

    // Bare Home during the grab must forward remotely rather than matching Super+Alt+Home.
    cap_a.push_raw(Event::Key {
        code: KeyCode::HOME,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::HOME,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    assert!(cap_a.is_grabbed());

    // Pressing the full hotkey sequence while grabbed must still release back Home.
    for code in [KeyCode::LEFT_META, KeyCode::LEFT_ALT, KeyCode::HOME] {
        cap_a.push_raw(Event::Key {
            code,
            state: KeyState::Press,
        });
    }
    cap_a.wait_grabbed(false, Duration::from_secs(2));

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p8c_controlled_input_gating_drops_after_target_locked_and_leave() {
    let dir = TempDir::new("p8c-gate");
    let cfg_a = test_daemon_config(&dir, "p8c-alpha");
    let cfg_b = test_daemon_config(&dir, "p8c-beta");

    let ipc_a = cfg_a.ipc_endpoint.clone();
    let ipc_b = cfg_b.ipc_endpoint.clone();

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(&ipc_a, &ipc_b, daemon_b.local_addr(), None, true);

    let mut c_a = IpcClient::connect(&ipc_a).unwrap();
    c_a.set_layout("p8c-alpha", LayoutRelation::LeftOf, "p8c-beta")
        .unwrap();

    let sub_a = IpcClient::connect(&ipc_a).unwrap().subscribe().unwrap();

    // 1. Grab B, confirm input works while controlled, then simulate TargetLocked.
    c_a.go_peer("p8c-beta").unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));

    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            matches!(
                e,
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press
                }
            )
        },
        Duration::from_secs(2),
    );

    let releases_before = emit_b.release_all_count.load(Ordering::Acquire);
    cap_b.push_idle(IdleEvent::CannotInject(CannotInjectReason::TargetLocked));
    let _ret = wait_ipc_event(&sub_a, Duration::from_secs(2), |ev| match ev {
        ipc_event::Kind::FocusReturned(fr) => {
            fr.reason == FocusReturnReason::TargetLocked as i32 && fr.centered_cursor
        }
        _ => false,
    });
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));
    emit_b.wait_release_all_at_least(releases_before + 1, Duration::from_secs(2));

    let count_after_lock = emit_b.emitted.lock().unwrap().len();
    cap_a.push_raw(Event::Key {
        code: KeyCode::Z,
        state: KeyState::Press,
    });
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        emit_b.emitted.lock().unwrap().len(),
        count_after_lock,
        "input must not be emitted while B is locked/uncontrolled"
    );

    // 2. Re-enter control, trigger FocusLeave via Home, verify input drops cleanly.
    c_a.go_peer("p8c-beta").unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));
    c_a.go_home().unwrap();
    cap_a.wait_grabbed(false, Duration::from_secs(2));
    cap_b.wait_controlled(false, Duration::from_secs(2));

    let count_after_home = emit_b.emitted.lock().unwrap().len();
    cap_a.push_raw(Event::Key {
        code: KeyCode::X,
        state: KeyState::Press,
    });
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        emit_b.emitted.lock().unwrap().len(),
        count_after_home,
        "raw key after returning home must not leak to peer"
    );

    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn p8c_end_session_releases_grab_notifies_peer_and_cleans_ipc() {
    let dir = TempDir::new("p8c-endsession");
    let mut cfg_a = test_daemon_config(&dir, "endsess-alpha");
    let cfg_b = test_daemon_config(&dir, "endsess-beta");

    let shutdown_fired = Arc::new(AtomicBool::new(false));
    let shutdown_fired_cb = Arc::clone(&shutdown_fired);
    cfg_a.on_shutdown = Some(Arc::new(move || {
        shutdown_fired_cb.store(true, Ordering::Release);
    }));

    let ipc_a = cfg_a.ipc_endpoint.clone();
    let ipc_b = cfg_b.ipc_endpoint.clone();

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(&ipc_a, &ipc_b, daemon_b.local_addr(), None, true);

    let mut c_a = IpcClient::connect(&ipc_a).unwrap();
    c_a.set_layout("endsess-alpha", LayoutRelation::LeftOf, "endsess-beta")
        .unwrap();
    c_a.go_peer("endsess-beta").unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_b.wait_controlled(true, Duration::from_secs(2));

    let releases_before = emit_b.release_all_count.load(Ordering::Acquire);
    cap_a.push_idle(IdleEvent::EndSession);

    let deadline = Instant::now() + Duration::from_secs(2);
    while !shutdown_fired.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "on_shutdown was not triggered by IdleEvent::EndSession"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Main's ShutdownWaiter invokes `daemon.shutdown()` once woken by `on_shutdown`.
    daemon_a.shutdown();
    assert!(!cap_a.is_grabbed());
    cap_b.wait_controlled(false, Duration::from_secs(2));
    emit_b.wait_release_all_at_least(releases_before + 1, Duration::from_secs(2));

    #[cfg(unix)]
    assert!(
        !dir.0.join("ipc").join("endsess-alpha.sock").exists(),
        "IPC socket path should be cleaned up on EndSession shutdown"
    );

    let mut c_b = IpcClient::connect(&ipc_b).unwrap();
    let peers_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let peers = c_b.list_peers().unwrap();
        if peers.trusted.iter().all(|p| !p.connected) {
            break;
        }
        assert!(
            Instant::now() < peers_deadline,
            "peer B did not observe Disconnect(Shutdown)"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    daemon_b.shutdown();
}

#[test]
fn p8c_interface_change_fake_watcher_refreshes_hints_and_triggers_immediate_reconnect() {
    let dir = TempDir::new("p8c-netwatch");
    let cfg_a = test_daemon_config(&dir, "nw-alpha");
    let mut cfg_b = test_daemon_config(&dir, "nw-beta");

    let clock_b = Arc::new(omniput_net::ManualClock::new());
    let fake_watcher = omniput_core::net_watch::FakeNetworkWatcher::new();
    cfg_b.clock = clock_b;
    cfg_b.network_watcher = fake_watcher.source();

    let ipc_a = cfg_a.ipc_endpoint.clone();
    let ipc_b = cfg_b.ipc_endpoint.clone();
    let state_b_path = cfg_b.state_path.clone();

    let (mut daemon_a, _cap_a, _emit_a) = spawn_test_daemon(cfg_a.clone());
    let (mut daemon_b, _cap_b, _emit_b) = spawn_test_daemon(cfg_b);
    let fp_b = daemon_b.local_fingerprint();

    // Keep a stable UDP relay socket open so restarting daemon_a never hits
    // ephemeral port reuse / AddrInUse under heavy parallel test load.
    let relay = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let relay_addr = relay.local_addr().unwrap();
    relay
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let target_a = Arc::new(Mutex::new(daemon_a.local_addr()));
    let target_b = daemon_b.local_addr();
    let relay_stop = Arc::new(AtomicBool::new(false));
    let target_a_c = Arc::clone(&target_a);
    let relay_stop_c = Arc::clone(&relay_stop);
    let relay_thread = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !relay_stop_c.load(Ordering::Acquire) {
            if let Ok((n, src)) = relay.recv_from(&mut buf) {
                let dst = if src == target_b {
                    *target_a_c.lock().unwrap()
                } else {
                    target_b
                };
                let _ = relay.send_to(&buf[..n], dst);
            }
        }
    });

    pair_daemons_via_ipc(&ipc_b, &ipc_a, relay_addr, None, true);

    // Verify own address hints were populated on startup.
    let st_b = omniput_config::ManagedState::load_or_default(&state_b_path).unwrap();
    let local_b_hex = fp_b.to_hex();
    let b_hints = st_b
        .member(&local_b_hex)
        .map(|m| m.addr_hints.clone())
        .unwrap_or_default();
    assert!(
        !b_hints.is_empty(),
        "daemon B should publish local addr_hints in ManagedState"
    );

    // Shut down A and wait until B's ControlLoop has emitted PeerChanged(connected=false)
    // and entered pending_reconnects before A2 spawns.
    let sub_b = IpcClient::connect(&ipc_b).unwrap().subscribe().unwrap();
    daemon_a.shutdown();
    wait_ipc_event(
        &sub_b,
        Duration::from_secs(2),
        |ev| matches!(ev, ipc_event::Kind::PeerChanged(pc) if !pc.connected),
    );
    drop(sub_b);
    let mut c_b = IpcClient::connect(&ipc_b).unwrap();
    assert!(
        c_b.list_peers()
            .unwrap()
            .trusted
            .iter()
            .all(|p| !p.connected),
        "B must report A disconnected after PeerChanged(connected=false)"
    );

    // Point A's stored address for B at a dead UDP port so A2 does not
    // initiate a connection to B on startup; B must initiate reconnect when its
    // interface watcher fires.
    let dead_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_sock.local_addr().unwrap();
    drop(dead_sock);
    let mut trust_a =
        omniput_net::TrustStore::load_or_create(cfg_a.trust_path.clone(), &cfg_a.device_name)
            .unwrap();
    trust_a.update_peer_addr(&fp_b, dead_addr);
    trust_a.save_atomic().unwrap();
    let mut state_a = omniput_config::ManagedState::load_or_default(&cfg_a.state_path).unwrap();
    if let Some(m) = state_a
        .members
        .iter_mut()
        .find(|m| m.fingerprint == local_b_hex)
    {
        m.addr_hints.clear();
    }
    state_a.save_atomic(&cfg_a.state_path).unwrap();

    // Bring A back on a fresh ephemeral port and point the relay to it.
    let (mut daemon_a2, _cap_a2, _emit_a2) = spawn_test_daemon(cfg_a);
    *target_a.lock().unwrap() = daemon_a2.local_addr();

    std::thread::sleep(Duration::from_millis(100));
    assert!(
        c_b.list_peers()
            .unwrap()
            .trusted
            .iter()
            .all(|p| !p.connected),
        "B must stay disconnected while ManualClock backoff is frozen"
    );

    // Trigger FakeNetworkWatcher -> CoreMsg::NetworkInterfacesChanged -> immediate reconnect!
    fake_watcher.trigger();

    let reconn_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if c_b
            .list_peers()
            .unwrap()
            .trusted
            .iter()
            .any(|p| p.connected)
        {
            break;
        }
        assert!(
            Instant::now() < reconn_deadline,
            "interface change did not trigger immediate reconnect"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    relay_stop.store(true, Ordering::Release);
    let _ = relay_thread.join();
    daemon_a2.shutdown();
    daemon_b.shutdown();
}

#[test]
fn fatal_capture_exit_reason_propagates_and_flushes_logger() {
    let dir = TempDir::new("fatal-reason-log");
    let mut cfg = test_daemon_config(&dir, "win-fatal");
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let flushes = Arc::new(AtomicUsize::new(0));
    let logs_w = Arc::clone(&logs);
    let flushes_w = Arc::clone(&flushes);
    cfg.logger = DaemonLogger::with_flush(
        move |line| logs_w.lock().unwrap().push(line.to_string()),
        move || {
            flushes_w.fetch_add(1, Ordering::AcqRel);
        },
    );

    let fatal_seen = Arc::new(Mutex::new(None::<String>));
    let fatal_seen_w = Arc::clone(&fatal_seen);
    cfg.on_fatal = Some(Arc::new(move |msg| {
        *fatal_seen_w.lock().unwrap() = Some(msg.to_string());
    }));

    let (mut daemon, cap, _emit) = spawn_test_daemon(cfg);

    let specific_reason =
        "capture message-loop failed at GetMessageW (OS error 5: Access is denied)";
    cap.push_idle_error(FakeError(format!("fatal: {specific_reason}")));

    let deadline = Instant::now() + Duration::from_secs(3);
    let callback_msg = loop {
        if let Some(msg) = fatal_seen.lock().unwrap().clone() {
            break msg;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fatal callback"
        );
        thread::sleep(Duration::from_millis(10));
    };

    assert!(daemon.is_fatal());
    assert!(
        callback_msg.contains("omniput-core-capture failed:")
            && callback_msg.contains(specific_reason),
        "unexpected fatal callback message: {callback_msg}"
    );
    let fatal_err = daemon.fatal_error().expect("fatal_error should be set");
    assert!(
        fatal_err.contains(specific_reason),
        "fatal_error missing specific cause: {fatal_err}"
    );
    assert!(
        flushes.load(Ordering::Acquire) >= 1,
        "logger must be flushed before shutdown on fatal trigger"
    );

    let flushes_before_shutdown = flushes.load(Ordering::Acquire);
    daemon.shutdown();
    assert!(flushes.load(Ordering::Acquire) > flushes_before_shutdown);

    let recorded = logs.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|l| l.contains("omniput-core: fatal:") && l.contains(specific_reason)),
        "fatal log line missing specific reason: {recorded:?}"
    );
}

#[derive(Clone, Copy)]
enum ScriptedCaptureBehavior {
    PanicOnSignal,
    StallUntilReleased,
}

struct ScriptedCaptureControl {
    behavior: ScriptedCaptureBehavior,
    trigger: AtomicBool,
    release: AtomicBool,
    exited: AtomicBool,
    lock: Mutex<()>,
    cv: Condvar,
}

impl ScriptedCaptureControl {
    fn new(behavior: ScriptedCaptureBehavior) -> Arc<Self> {
        Arc::new(Self {
            behavior,
            trigger: AtomicBool::new(false),
            release: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            lock: Mutex::new(()),
            cv: Condvar::new(),
        })
    }
}

struct ScriptedCaptureBackend {
    ctrl: Arc<ScriptedCaptureControl>,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

struct ScriptedCaptureSession;

impl GrabRelease for ScriptedCaptureSession {
    fn release(&mut self) {}
}

impl CaptureSession for ScriptedCaptureSession {
    type Error = FakeError;

    fn set_release_cursor_hint(&mut self, _hint: ReleaseCursorHint) {}

    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        _on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        thread::sleep(timeout.unwrap_or(Duration::from_millis(5)));
        Ok(ControlFlow::Continue(()))
    }
}

impl EdgeMonitor for ScriptedCaptureBackend {
    type Error = FakeError;

    fn set_monitored_edges(&mut self, _edges: &[Edge]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn set_controlled_mode(&mut self, _state: ControlledState) -> Result<(), Self::Error> {
        Ok(())
    }

    fn clear_held_state(&mut self) {}

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        _on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        thread::sleep(timeout.unwrap_or(Duration::from_millis(5)));
        Ok(ControlFlow::Continue(()))
    }

    fn dispatch_idle(
        &mut self,
        timeout: Option<Duration>,
        _on_event: &mut dyn FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        match self.ctrl.behavior {
            ScriptedCaptureBehavior::PanicOnSignal => {
                if self.ctrl.trigger.load(Ordering::Acquire) {
                    panic!("simulated Win32 hook thread panic");
                }
                thread::sleep(timeout.unwrap_or(Duration::from_millis(5)));
                Ok(ControlFlow::Continue(()))
            }
            ScriptedCaptureBehavior::StallUntilReleased => {
                if self.ctrl.trigger.load(Ordering::Acquire) {
                    let mut guard = self.ctrl.lock.lock().unwrap();
                    while !self.ctrl.release.load(Ordering::Acquire) {
                        guard = self.ctrl.cv.wait(guard).unwrap();
                    }
                    self.ctrl.exited.store(true, Ordering::Release);
                    return Ok(ControlFlow::Break(()));
                }
                thread::sleep(timeout.unwrap_or(Duration::from_millis(5)));
                Ok(ControlFlow::Continue(()))
            }
        }
    }
}

impl CaptureBackend for ScriptedCaptureBackend {
    type Error = FakeError;
    type Session<'a>
        = ScriptedCaptureSession
    where
        Self: 'a;

    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
        Ok(GrabGuard::new(ScriptedCaptureSession))
    }
}

#[test]
fn capture_thread_panic_reports_fatal_and_shuts_down_with_net_node() {
    let dir = TempDir::new("panic-shutdown");
    let mut cfg = test_daemon_config(&dir, "win-panic");
    let fatal_seen = Arc::new(Mutex::new(None::<String>));
    let fatal_seen_w = Arc::clone(&fatal_seen);
    cfg.on_fatal = Some(Arc::new(move |msg| {
        *fatal_seen_w.lock().unwrap() = Some(msg.to_string());
    }));

    let ctrl = ScriptedCaptureControl::new(ScriptedCaptureBehavior::PanicOnSignal);
    let ctrl_c = Arc::clone(&ctrl);
    let screen = FakeScreen::new(1920, 1080);
    let emit = FakeEmitState::new();
    let cap_state = FakeCaptureState::new();

    let mut daemon = CoreDaemon::start(
        cfg,
        move || {
            Ok(ScriptedCaptureBackend {
                ctrl: ctrl_c,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakeEmitBackend {
                shared: emit,
                cap: cap_state,
                screen,
                measure_tap: None,
                last_motion_at: None,
                _not_send: std::marker::PhantomData,
            })
        },
        || Ok(StaticPointerEnvironmentReader::default()),
    )
    .unwrap();

    ctrl.trigger.store(true, Ordering::Release);

    let deadline = Instant::now() + Duration::from_secs(3);
    let msg = loop {
        if let Some(m) = fatal_seen.lock().unwrap().clone() {
            break m;
        }
        assert!(
            Instant::now() < deadline,
            "panic was not reported via fatal"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(
        msg.contains("omniput-core-capture") && msg.contains("panicked"),
        "unexpected panic fatal message: {msg}"
    );

    let t0 = Instant::now();
    daemon.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "shutdown hung after capture thread panic: {:?}",
        t0.elapsed()
    );
}

#[test]
fn shutdown_does_not_hang_when_capture_thread_stalls() {
    let dir = TempDir::new("stall-shutdown");
    let cfg = test_daemon_config(&dir, "win-stall");

    let ctrl = ScriptedCaptureControl::new(ScriptedCaptureBehavior::StallUntilReleased);
    let ctrl_c = Arc::clone(&ctrl);
    let screen = FakeScreen::new(1920, 1080);
    let emit = FakeEmitState::new();
    let cap_state = FakeCaptureState::new();

    let mut daemon = CoreDaemon::start(
        cfg,
        move || {
            Ok(ScriptedCaptureBackend {
                ctrl: ctrl_c,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakeEmitBackend {
                shared: emit,
                cap: cap_state,
                screen,
                measure_tap: None,
                last_motion_at: None,
                _not_send: std::marker::PhantomData,
            })
        },
        || Ok(StaticPointerEnvironmentReader::default()),
    )
    .unwrap();

    ctrl.trigger.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(40));

    let t0 = Instant::now();
    daemon.shutdown();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "shutdown hung waiting on stalled capture thread: {elapsed:?}"
    );

    ctrl.release.store(true, Ordering::Release);
    ctrl.cv.notify_all();
    let release_deadline = Instant::now() + Duration::from_secs(2);
    while !ctrl.exited.load(Ordering::Acquire) && Instant::now() < release_deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn p9a_concurrent_multi_mib_blob_never_delays_or_reorders_input() {
    use omniput_module_sdk::{
        BlobOutcome, ModuleClient, ModuleEvent, ModuleOptions, ReconnectPolicy,
    };

    let dir = TempDir::new("blob-input-prio");
    let cfg_a = test_daemon_config(&dir, "alice");
    let cfg_b = test_daemon_config(&dir, "bob");
    let ep_a = cfg_a.ipc_endpoint.clone();
    let ep_b = cfg_b.ipc_endpoint.clone();

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, cap_b, emit_b) = spawn_test_daemon(cfg_b);
    let fp_b = daemon_b.local_fingerprint().to_hex();

    pair_daemons_via_ipc(&ep_a, &ep_b, daemon_b.local_addr(), None, true);
    let mut ipc_a = IpcClient::connect(&ep_a).unwrap();
    wait_peer_connected_state(&mut ipc_a, "bob", true, Duration::from_secs(5));

    let policy = ReconnectPolicy {
        base_delay: Duration::from_millis(15),
        max_delay: Duration::from_millis(60),
    };
    let mut mod_a = ModuleClient::connect(
        ModuleOptions::new("echo", 1)
            .with_endpoint(ep_a.clone())
            .with_reconnect_policy(policy.clone()),
    )
    .unwrap();
    let mut mod_b = ModuleClient::connect(
        ModuleOptions::new("echo", 1)
            .with_endpoint(ep_b.clone())
            .with_reconnect_policy(policy),
    )
    .unwrap();

    // Wait until both daemons have exchanged module presence for `"echo"`.
    let pres_dl = Instant::now() + Duration::from_secs(5);
    while mod_a.peers_with_module().is_empty() || mod_b.peers_with_module().is_empty() {
        assert!(
            Instant::now() < pres_dl,
            "timed out waiting for module presence"
        );
        let _ = mod_a.recv_event_timeout(Duration::from_millis(15));
        let _ = mod_b.recv_event_timeout(Duration::from_millis(15));
    }

    // Grab focus onto `bob`.
    ipc_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(3));
    cap_b.wait_controlled(true, Duration::from_secs(3));

    // Launch a 2 MiB blob transfer while simultaneously streaming 40 tagged mouse
    // deltas through the capture->UDP->emit pipeline.
    let blob_len = 2 * 1024 * 1024;
    let payload: Vec<u8> = (0usize..blob_len)
        .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
        .collect();
    let tid = mod_a.send_blob(&fp_b, &payload).unwrap();

    let count = 40i32;
    let t_input_start = Instant::now();
    for i in 1..=count {
        cap_a.push_raw(Event::PointerMotion { dx: i, dy: 0 });
        thread::sleep(Duration::from_millis(2));
    }
    for i in 1..=count {
        emit_b.wait_for_event(
            |e| matches!(e, Event::PointerMotion { dx, dy: 0 } if *dx == i),
            Duration::from_secs(5),
        );
    }
    let input_elapsed = t_input_start.elapsed();
    assert!(
        input_elapsed < Duration::from_secs(3),
        "input stream delayed by concurrent blob transfer: {input_elapsed:?}"
    );

    let ordered: Vec<i32> = emit_b
        .emitted
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::PointerMotion { dx, dy: 0 } => Some(*dx),
            _ => None,
        })
        .collect();
    assert_eq!(ordered, (1..=count).collect::<Vec<_>>());

    // Confirm the 2 MiB blob also finishes intact on both ends.
    let mut sender_done = false;
    let mut receiver_data: Option<Vec<u8>> = None;
    let mut receiver_done = false;
    let blob_dl = Instant::now() + Duration::from_secs(10);
    while !(sender_done && receiver_data.is_some() && receiver_done) {
        assert!(
            Instant::now() < blob_dl,
            "timed out finishing 2 MiB blob (sender_done={sender_done}, rx_data={}, rx_done={receiver_done})",
            receiver_data.is_some()
        );
        if let Ok(ev) = mod_a.recv_event_timeout(Duration::from_millis(15))
            && let ModuleEvent::BlobFinished {
                transfer_id,
                outcome,
                ..
            } = ev
            && transfer_id == tid
        {
            assert_eq!(outcome, BlobOutcome::Completed);
            sender_done = true;
        }
        if let Ok(ev) = mod_b.recv_event_timeout(Duration::from_millis(15)) {
            match ev {
                ModuleEvent::BlobReceived { data, .. } => receiver_data = Some(data),
                ModuleEvent::BlobFinished { outcome, .. } => {
                    assert_eq!(outcome, BlobOutcome::Completed);
                    receiver_done = true;
                }
                _ => {}
            }
        }
    }
    assert_eq!(receiver_data.unwrap(), payload);

    mod_a.shutdown();
    mod_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn displaced_go_callers_receive_error_and_never_hang() {
    let dir = TempDir::new("double-go");
    let cfg_a = test_daemon_config(&dir, "alice");
    let cfg_b = test_daemon_config(&dir, "bob");
    let ep_a = cfg_a.ipc_endpoint.clone();
    let ep_b = cfg_b.ipc_endpoint.clone();

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, _emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(&ep_a, &ep_b, daemon_b.local_addr(), None, true);
    let mut ipc_a = IpcClient::connect(&ep_a).unwrap();
    wait_peer_connected_state(&mut ipc_a, "bob", true, Duration::from_secs(5));

    // Hold capture inside `grab()` so the first `go` stays in `pending_client_ack`.
    cap_a.grab_blocked.store(true, Ordering::Release);

    let ep_a1 = ep_a.clone();
    let t1 = thread::spawn(move || IpcClient::connect(&ep_a1).unwrap().go_peer("bob"));

    let dl = Instant::now() + Duration::from_secs(3);
    while cap_a.grab_entered.load(Ordering::Acquire) < 1 {
        assert!(Instant::now() < dl, "timed out waiting for grab entry");
        thread::sleep(Duration::from_millis(5));
    }

    // Second concurrent `go_peer` displaces the first; first caller must get an error immediately.
    let ep_a2 = ep_a.clone();
    let t2 = thread::spawn(move || IpcClient::connect(&ep_a2).unwrap().go_peer("bob"));

    let err1 = t1
        .join()
        .unwrap()
        .expect_err("displaced first go_peer must fail, not hang");
    assert!(
        err1.to_string().contains("superseded"),
        "unexpected displaced go error: {err1}"
    );

    // Unblock grab so the second `go_peer` finishes cleanly, then return home.
    cap_a.grab_blocked.store(false, Ordering::Release);
    cap_a.wake.notify_all();
    t2.join().unwrap().unwrap();
    assert!(
        cap_a.clear_edge_hit_calls.load(Ordering::Acquire) >= 1,
        "non-edge go_peer must clear any stale pending edge hit"
    );
    ipc_a.go_home().unwrap();
    cap_a.wait_grabbed(false, Duration::from_secs(3));

    // Now test a pending `go_peer` displaced by an internal `ack: None` focus
    // return (`daemon_b.shutdown()` -> `request_return_to_local(..., None)`).
    let entered_before = cap_a.grab_entered.load(Ordering::Acquire);
    cap_a.grab_blocked.store(true, Ordering::Release);
    let ep_a3 = ep_a.clone();
    let t3 = thread::spawn(move || IpcClient::connect(&ep_a3).unwrap().go_peer("bob"));

    let dl2 = Instant::now() + Duration::from_secs(3);
    while cap_a.grab_entered.load(Ordering::Acquire) == entered_before {
        assert!(
            Instant::now() < dl2,
            "timed out waiting for second grab entry"
        );
        thread::sleep(Duration::from_millis(5));
    }

    daemon_b.shutdown();

    let err3 = t3
        .join()
        .unwrap()
        .expect_err("go_peer superseded by peer disconnect must fail, not hang");
    assert!(
        err3.to_string().contains("superseded"),
        "unexpected disconnect-supersede error: {err3}"
    );

    cap_a.grab_blocked.store(false, Ordering::Release);
    cap_a.wake.notify_all();
    daemon_a.shutdown();
}

#[test]
fn p12a_fast_session_replacement_resets_controlled_and_mirror_focus() {
    let dir = TempDir::new("p12a-session-replace");

    let clock_b = Arc::new(ManualClock::new());
    let mut cfg_b = test_daemon_config(&dir, "beta");
    cfg_b.clock = clock_b;
    cfg_b.net.timing.liveness_timeout = Duration::from_secs(10);
    let ep_b = cfg_b.ipc_endpoint.clone();
    let (mut daemon_b, cap_b, emit_b) = spawn_test_daemon(cfg_b);
    let fp_b = daemon_b.local_fingerprint();
    let addr_b = daemon_b.local_addr();

    let trust_a_path = dir.0.join("alpha.trust.ctmt");
    let mut net_cfg_a = NetConfig::loopback("alpha");
    net_cfg_a.timing = fast_timing();
    net_cfg_a.timing.liveness_timeout = Duration::from_secs(10);
    let (mut node_a, rx_a) = NetNode::bind_with_clock(
        net_cfg_a.clone(),
        TrustStore::load_or_create(trust_a_path.clone(), "alpha").unwrap(),
        Arc::new(ManualClock::new()),
    )
    .unwrap();

    // Pair node_a <-> daemon_b.
    let sub_b = IpcClient::connect(&ep_b).unwrap().subscribe().unwrap();
    let mut ipc_b = IpcClient::connect(&ep_b).unwrap();
    assert!(matches!(
        ipc_b
            .request(client_message::Kind::AcceptPairing(AcceptPairingRequest {
                duration_secs: 60,
            }))
            .unwrap(),
        daemon_response::Result::AcceptPairing(_)
    ));
    let id_a = node_a.start_pairing(addr_b).unwrap();
    let dl_pair = Instant::now() + Duration::from_secs(3);
    let code_a = loop {
        let rem = dl_pair.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for node_a PairingRequested"
        );
        if let NetEvent::PairingRequested { code, .. } = rx_a.recv_timeout(rem).unwrap() {
            break code;
        }
    };
    let (id_b, code_b) = wait_ipc_pairing_req(&sub_b, Duration::from_secs(3));
    assert_eq!(code_a, code_b);

    node_a.respond_pairing(id_a, true).unwrap();
    ipc_b
        .request(client_message::Kind::RespondPairing(
            RespondPairingRequest {
                pairing_id: id_b,
                accept: true,
            },
        ))
        .unwrap();
    let dl_conn = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_conn.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for initial node_a PeerConnected"
        );
        if matches!(rx_a.recv_timeout(rem).unwrap(), NetEvent::PeerConnected { peer, .. } if peer == fp_b)
        {
            break;
        }
    }
    wait_ipc_event(
        &sub_b,
        Duration::from_secs(3),
        |k| matches!(k, ipc_event::Kind::PeerChanged(pc) if pc.peer_name == "alpha" && pc.connected),
    );
    wait_peer_connected_state(&mut ipc_b, "alpha", true, Duration::from_secs(3));

    // Part 1: A controls B and holds KeyCode::A on B.
    let mut scratch = omniput_net::SendScratch::new();
    node_a
        .send_focus_enter(&fp_b, Some(NetEdge::Right), 0.5)
        .unwrap();
    cap_b.wait_controlled(true, Duration::from_secs(3));
    wait_ipc_event(&sub_b, Duration::from_secs(3), |k| {
        matches!(
            k,
            ipc_event::Kind::FocusChanged(fc) if fc.reason == FocusChangeReason::RemoteEnter as i32
        )
    });

    node_a
        .send_input(
            &fp_b,
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            &mut scratch,
        )
        .unwrap();
    emit_b.wait_for_event(
        |e| {
            matches!(
                e,
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press
                }
            )
        },
        Duration::from_secs(3),
    );

    let rel_before = emit_b.release_all_count.load(Ordering::Acquire);

    // Simulate A crashing silently and restarting immediately with the same identity
    // before B's liveness timeout elapses.
    node_a.reset_all_sessions();
    node_a.shutdown();
    let (mut node_a2, rx_a2) = NetNode::bind_with_clock(
        net_cfg_a.clone(),
        TrustStore::load(trust_a_path.clone()).unwrap(),
        Arc::new(ManualClock::new()),
    )
    .unwrap();
    node_a2.connect_peer(&fp_b, addr_b).unwrap();

    let dl_reconn = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_reconn.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for node_a2 PeerConnected"
        );
        if matches!(rx_a2.recv_timeout(rem).unwrap(), NetEvent::PeerConnected { peer, .. } if peer == fp_b)
        {
            break;
        }
    }

    // B must release all held keys/buttons, exit controlled mode, and process
    // disconnect -> connect in order.
    emit_b.wait_release_all_at_least(rel_before + 1, Duration::from_secs(3));
    cap_b.wait_controlled(false, Duration::from_secs(3));

    let mut saw_disc = false;
    let mut saw_remote_leave = false;
    let dl_ipc = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_ipc.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for B disconnect/reconnect IPC events"
        );
        if let Some(ev) = sub_b.recv_event_timeout(rem).unwrap()
            && let Some(kind) = ev.kind
        {
            match kind {
                ipc_event::Kind::PeerChanged(pc) if pc.peer_name == "alpha" && !pc.connected => {
                    saw_disc = true;
                }
                ipc_event::Kind::FocusChanged(fc)
                    if fc.reason == FocusChangeReason::RemoteLeave as i32 =>
                {
                    saw_remote_leave = true;
                }
                ipc_event::Kind::PeerChanged(pc) if pc.peer_name == "alpha" && pc.connected => {
                    assert!(
                        saw_disc,
                        "B emitted PeerChanged(connected=true) without PeerChanged(connected=false) first"
                    );
                    assert!(
                        saw_remote_leave,
                        "B emitted PeerChanged(connected=true) without exiting controlled mode first"
                    );
                    break;
                }
                _ => {}
            }
        }
    }

    // New session must work: A can take control again (with fresh focus_seq=1) and send input.
    let emitted_since = emit_b.emitted.lock().unwrap().len();
    node_a2
        .send_focus_enter(&fp_b, Some(NetEdge::Right), 0.5)
        .unwrap();
    cap_b.wait_controlled(true, Duration::from_secs(3));
    node_a2
        .send_input(
            &fp_b,
            Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            },
            &mut scratch,
        )
        .unwrap();
    emit_b.wait_for_event_since(
        emitted_since,
        |e| {
            matches!(
                e,
                Event::Key {
                    code: KeyCode::B,
                    state: KeyState::Press
                }
            )
        },
        Duration::from_secs(3),
    );
    node_a2
        .send_input(
            &fp_b,
            Event::Key {
                code: KeyCode::B,
                state: KeyState::Release,
            },
            &mut scratch,
        )
        .unwrap();
    emit_b.wait_for_event_since(
        emitted_since,
        |e| {
            matches!(
                e,
                Event::Key {
                    code: KeyCode::B,
                    state: KeyState::Release
                }
            )
        },
        Duration::from_secs(3),
    );
    node_a2.send_focus_leave(&fp_b).unwrap();
    cap_b.wait_controlled(false, Duration::from_secs(3));

    // Part 2 (Mirror case): B is grabbing and forwarding to A when A restarts rapidly.
    ipc_b.go_peer("alpha").unwrap();
    cap_b.wait_grabbed(true, Duration::from_secs(3));
    let dl_fe = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_fe.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for FocusEnter on node_a2"
        );
        if matches!(
            rx_a2.recv_timeout(rem).unwrap(),
            NetEvent::FocusEnterReceived { peer, .. } if peer == fp_b
        ) {
            break;
        }
    }
    cap_b.push_raw(Event::Key {
        code: KeyCode::C,
        state: KeyState::Press,
    });
    let dl_key_c = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_key_c.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for Key::C on node_a2");
        if matches!(
            rx_a2.recv_timeout(rem).unwrap(),
            NetEvent::InputReceived {
                peer,
                event: Event::Key {
                    code: KeyCode::C,
                    state: KeyState::Press,
                },
                ..
            } if peer == fp_b
        ) {
            break;
        }
    }

    node_a2.reset_all_sessions();
    node_a2.shutdown();
    let (mut node_a3, rx_a3) = NetNode::bind_with_clock(
        net_cfg_a,
        TrustStore::load(trust_a_path).unwrap(),
        Arc::new(ManualClock::new()),
    )
    .unwrap();
    node_a3.connect_peer(&fp_b, addr_b).unwrap();

    let dl_reconn3 = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_reconn3.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for node_a3 PeerConnected"
        );
        if matches!(rx_a3.recv_timeout(rem).unwrap(), NetEvent::PeerConnected { peer, .. } if peer == fp_b)
        {
            break;
        }
    }

    cap_b.wait_grabbed(false, Duration::from_secs(3));
    let mut saw_disc2 = false;
    let mut saw_conn2 = false;
    let mut saw_focus_returned = false;
    let dl_ipc2 = Instant::now() + Duration::from_secs(3);
    while !(saw_conn2 && saw_focus_returned) {
        let rem = dl_ipc2.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for mirror disconnect/reconnect/return IPC events (disc={saw_disc2}, conn={saw_conn2}, ret={saw_focus_returned})"
        );
        if let Some(ev) = sub_b.recv_event_timeout(rem).unwrap()
            && let Some(kind) = ev.kind
        {
            match kind {
                ipc_event::Kind::PeerChanged(pc) if pc.peer_name == "alpha" && !pc.connected => {
                    saw_disc2 = true;
                }
                ipc_event::Kind::PeerChanged(pc) if pc.peer_name == "alpha" && pc.connected => {
                    assert!(
                        saw_disc2,
                        "mirror PeerChanged(connected=true) arrived without preceding PeerChanged(connected=false)"
                    );
                    saw_conn2 = true;
                }
                ipc_event::Kind::FocusReturned(fr)
                    if fr.reason == FocusReturnReason::TargetDisconnected as i32 =>
                {
                    saw_focus_returned = true;
                }
                _ => {}
            }
        }
    }

    // B can grab onto A again on the new session and forward input cleanly,
    // without leaking stale Key::C Release or FocusLeave from the dead session.
    ipc_b.go_peer("alpha").unwrap();
    cap_b.wait_grabbed(true, Duration::from_secs(3));
    cap_b.push_raw(Event::Key {
        code: KeyCode::D,
        state: KeyState::Press,
    });
    let dl_key_d = Instant::now() + Duration::from_secs(3);
    loop {
        let rem = dl_key_d.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for Key::D on node_a3");
        match rx_a3.recv_timeout(rem).unwrap() {
            NetEvent::FocusLeaveReceived { .. } => {
                panic!("stale FocusLeave must not be sent onto replacement session");
            }
            NetEvent::InputReceived {
                event:
                    Event::Key {
                        code: KeyCode::C,
                        state: KeyState::Release,
                    },
                ..
            } => {
                panic!("stale Key::C Release must not be sent onto replacement session");
            }
            NetEvent::InputReceived {
                peer,
                event:
                    Event::Key {
                        code: KeyCode::D,
                        state: KeyState::Press,
                    },
                ..
            } if peer == fp_b => break,
            _ => {}
        }
    }

    ipc_b.go_home().unwrap();
    cap_b.wait_grabbed(false, Duration::from_secs(3));
    node_a3.shutdown();
    daemon_b.shutdown();
}

#[test]
fn remap_rules_ipc_persistence_hot_reload_and_pause_release_held_keys() {
    use omniput_proto::ipc_wire::ipc::{
        RemapAction, RemapActionRemap, RemapActionSwap, RemapCondition, RemapRule, remap_action,
        remap_condition,
    };

    let dir = TempDir::new("remap-hot-reload");
    let cfg_a = test_daemon_config(&dir, "laptop");
    let cfg_b = test_daemon_config(&dir, "desktop");
    let expected_rules_path =
        omniput_config::default_rules_path(cfg_a.config_path.as_ref().unwrap());

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    let sub_a = IpcClient::connect(daemon_a.ipc_endpoint())
        .unwrap()
        .subscribe()
        .unwrap();

    // 1. GetRemapRules resolves sibling rules.ctmt automatically even when config.ctmt has no rule_files.
    let initial = client_a.get_remap_rules().unwrap();
    assert_eq!(
        initial.rules_path,
        expected_rules_path.display().to_string()
    );
    assert!(!initial.paused);
    assert!(initial.rules.is_empty());
    assert!(!client_a.status().unwrap().remap_paused);

    // 2. Invalid key name is rejected without creating rules.ctmt on disk.
    let invalid_err = client_a
        .set_remap_rules(vec![RemapRule {
            name: "bad".into(),
            when: Vec::new(),
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "NotAKey".into(),
                    to_key: "Esc".into(),
                })),
            }],
        }])
        .unwrap_err();
    assert!(matches!(
        invalid_err,
        omniput_ipc::IpcError::ConfigInvalid { .. }
    ));
    assert!(!expected_rules_path.exists());

    // 3. Enter remote grab on desktop, then SetRemapRules via IPC and verify immediate hot reload.
    client_a.go_peer("desktop").unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(3));

    let rules_v1 = vec![
        RemapRule {
            name: "local-caps".into(),
            when: Vec::new(),
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "CapsLock".into(),
                    to_key: "Esc".into(),
                })),
            }],
        },
        RemapRule {
            name: "desktop-mods".into(),
            when: vec![RemapCondition {
                kind: Some(remap_condition::Kind::ToPc("desktop".into())),
            }],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Swap(RemapActionSwap {
                    key_a: "LeftCtrl".into(),
                    key_b: "LeftMeta".into(),
                })),
            }],
        },
    ];
    let saved_v1 = client_a.set_remap_rules(rules_v1.clone()).unwrap();
    assert_eq!(
        saved_v1.saved_path,
        expected_rules_path.display().to_string()
    );
    assert_eq!(saved_v1.rules, rules_v1);
    assert!(expected_rules_path.exists());

    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::RemapRulesChanged(ev) if !ev.paused && ev.rules.len() == 2
        )
    });

    // Press CapsLock -> desktop receives Esc Press (held down!).
    // Press LeftCtrl -> desktop receives LeftMeta Press (per-target rule on source!).
    cap_a.push_raw(Event::Key {
        code: KeyCode::CAPS_LOCK,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    cap_a.push_raw(Event::Key {
        code: KeyCode::LEFT_CTRL,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_META,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    // 4. Hot-swap rules while Esc and LeftMeta are held -> both must be released cleanly!
    let rules_v2 = vec![RemapRule {
        name: "a-to-b".into(),
        when: Vec::new(),
        actions: vec![RemapAction {
            kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                from_key: "A".into(),
                to_key: "B".into(),
            })),
        }],
    }];
    client_a.set_remap_rules(rules_v2).unwrap();
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_META,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    // Press A -> desktop receives B Press (held).
    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    // 5. Pause remapping while B is held -> B Release emitted immediately, subsequent A passes through!
    let paused_resp = client_a.set_remap_paused(true).unwrap();
    assert!(paused_resp.paused);
    assert!(client_a.status().unwrap().remap_paused);
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Release,
    });

    // 6. Resume remapping -> saved A -> B rule works again immediately.
    let resumed_resp = client_a.set_remap_paused(false).unwrap();
    assert!(!resumed_resp.paused);
    assert!(!client_a.status().unwrap().remap_paused);

    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    cap_a.push_raw(Event::Key {
        code: KeyCode::A,
        state: KeyState::Release,
    });

    // 7. External edit of rules.ctmt triggers RulesWatcher hot-reload without restart.
    fs::write(
        &expected_rules_path,
        "c-to-d: (\n  when: ()\n  do: (remap: (C, D))\n)\n",
    )
    .unwrap();
    wait_ipc_event(&sub_a, Duration::from_secs(3), |e| {
        matches!(
            e,
            ipc_event::Kind::RemapRulesChanged(ev)
                if ev.rules.len() == 1 && ev.rules[0].name == "c-to-d"
        )
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::C,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::D,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    // Verify GetRemapRules reflects the externally edited file.
    let after_edit = client_a.get_remap_rules().unwrap();
    assert_eq!(after_edit.rules.len(), 1);
    assert_eq!(after_edit.rules[0].name, "c-to-d");

    client_a.go_home().unwrap();
    cap_a.wait_grabbed(false, Duration::from_secs(3));
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn local_remap_emits_via_local_inject_hot_reloads_and_pauses_cleanly() {
    use omniput_proto::ipc_wire::ipc::{RemapAction, RemapActionRemap, RemapRule, remap_action};

    let dir = TempDir::new("local-remap-pipeline");
    let cfg = test_daemon_config(&dir, "laptop");
    let (mut daemon, cap, emit) = spawn_test_daemon(cfg);
    let mut client = IpcClient::connect(daemon.ipc_endpoint()).unwrap();

    // Initially no local remap rules -> filter is empty and PC is not controlled.
    cap.wait_local_remap_keys(&[], Duration::from_secs(2));
    assert!(!cap.is_controlled());

    // 1. Configure remap(A, B) -> active local-remap key filter updates to [A].
    client
        .set_remap_rules(vec![RemapRule {
            name: "a-to-b".into(),
            when: Vec::new(),
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "A".into(),
                    to_key: "B".into(),
                })),
            }],
        }])
        .unwrap();
    cap.wait_local_remap_keys(&[KeyCode::A], Duration::from_secs(2));

    // 2. Inject LocalRemapKey(A, Press/Release) -> local EmitBackend receives B without entering Controlled mode.
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    assert!(!cap.is_controlled());

    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::A,
        state: KeyState::Release,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    // 3. Hold A (so B is held locally), then hot-reload rules to remap(C, D):
    //    held B must be released cleanly and filter must update to [C].
    emit.clear_events();
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::A,
        state: KeyState::Press,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    client
        .set_remap_rules(vec![RemapRule {
            name: "c-to-d".into(),
            when: Vec::new(),
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "C".into(),
                    to_key: "D".into(),
                })),
            }],
        }])
        .unwrap();
    cap.wait_local_remap_keys(&[KeyCode::C], Duration::from_secs(2));
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::B,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    // 4. Hold C (so D is held locally), then SetRemapPaused(true):
    //    held D must be released cleanly and filter must clear to [].
    emit.clear_events();
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::C,
        state: KeyState::Press,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::D,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );

    client.set_remap_paused(true).unwrap();
    cap.wait_local_remap_keys(&[], Duration::from_secs(2));
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::D,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    // 5. Resume remapping -> filter restores to [C] and C -> D works again.
    emit.clear_events();
    client.set_remap_paused(false).unwrap();
    cap.wait_local_remap_keys(&[KeyCode::C], Duration::from_secs(2));
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::C,
        state: KeyState::Press,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::D,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::C,
        state: KeyState::Release,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::D,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    daemon.shutdown();
}

#[test]
fn kvm_destination_tap_hold_layer_permissive_and_timeout_via_emit_tick() {
    use omniput_proto::ipc_wire::ipc::{
        RemapAction, RemapActionRemap, RemapActionTapHold, RemapCondition, RemapRule, remap_action,
        remap_action_tap_hold, remap_condition,
    };

    let dir = TempDir::new("kvm-taphold-layer");
    let cfg_a = test_daemon_config(&dir, "laptop");
    let cfg_b = test_daemon_config(&dir, "desktop");

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, emit_b) = spawn_test_daemon(cfg_b);

    pair_daemons_via_ipc(
        daemon_a.ipc_endpoint(),
        daemon_b.ipc_endpoint(),
        daemon_b.local_addr(),
        None,
        true,
    );

    let mut client_a = IpcClient::connect(daemon_a.ipc_endpoint()).unwrap();
    let mut client_b = IpcClient::connect(daemon_b.ipc_endpoint()).unwrap();

    // Configure destination-side rules on desktop (`target_chain` on emit thread):
    // Space tap -> Space, hold (80ms) -> Layer("nav"); on Layer("nav"), H -> Left.
    client_b
        .set_remap_rules(vec![
            RemapRule {
                name: "space-nav".into(),
                when: vec![RemapCondition {
                    kind: Some(remap_condition::Kind::ToPc("desktop".into())),
                }],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::TapHold(RemapActionTapHold {
                        from_key: "Space".into(),
                        tap_key: "Space".into(),
                        hold: Some(remap_action_tap_hold::Hold::HoldLayer("nav".into())),
                        ms: 80,
                        has_ms: true,
                    })),
                }],
            },
            RemapRule {
                name: "nav-h-left".into(),
                when: vec![
                    RemapCondition {
                        kind: Some(remap_condition::Kind::ToPc("desktop".into())),
                    },
                    RemapCondition {
                        kind: Some(remap_condition::Kind::Layer("nav".into())),
                    },
                ],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                        from_key: "H".into(),
                        to_key: "Left".into(),
                    })),
                }],
            },
        ])
        .unwrap();

    client_a.go_peer("desktop").unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(3));
    // Allow RulesWatcher's 50ms debounce for the rules.ctmt write to settle
    // before exercising timed tap-hold state on `target_chain`.
    thread::sleep(Duration::from_millis(120));

    // 1. Permissive hold: press Space, then tap H (Press+Release) before 80ms -> Left Press+Release.
    cap_a.push_raw(Event::Key {
        code: KeyCode::SPACE,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::H,
        state: KeyState::Press,
    });
    cap_a.push_raw(Event::Key {
        code: KeyCode::H,
        state: KeyState::Release,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    cap_a.push_raw(Event::Key {
        code: KeyCode::SPACE,
        state: KeyState::Release,
    });

    // 2. Timeout hold via emit-thread `on_tick`: hold Space > 80ms, then press H -> immediate Left Press.
    emit_b.clear_events();
    cap_a.push_raw(Event::Key {
        code: KeyCode::SPACE,
        state: KeyState::Press,
    });
    thread::sleep(Duration::from_millis(140));
    cap_a.push_raw(Event::Key {
        code: KeyCode::H,
        state: KeyState::Press,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    cap_a.push_raw(Event::Key {
        code: KeyCode::H,
        state: KeyState::Release,
    });
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    cap_a.push_raw(Event::Key {
        code: KeyCode::SPACE,
        state: KeyState::Release,
    });

    client_a.go_home().unwrap();
    cap_a.wait_grabbed(false, Duration::from_secs(3));
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn local_remap_tap_hold_quick_tap_and_timeout_via_capture_tick() {
    use omniput_proto::ipc_wire::ipc::{
        RemapAction, RemapActionTapHold, RemapRule, remap_action, remap_action_tap_hold,
    };

    let dir = TempDir::new("local-remap-taphold");
    let cfg = test_daemon_config(&dir, "laptop");
    let (mut daemon, cap, emit) = spawn_test_daemon(cfg);
    let mut client = IpcClient::connect(daemon.ipc_endpoint()).unwrap();

    client
        .set_remap_rules(vec![RemapRule {
            name: "caps-esc-ctrl".into(),
            when: Vec::new(),
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::TapHold(RemapActionTapHold {
                    from_key: "CapsLock".into(),
                    tap_key: "Esc".into(),
                    hold: Some(remap_action_tap_hold::Hold::HoldKey("LeftCtrl".into())),
                    ms: 80,
                    has_ms: true,
                })),
            }],
        }])
        .unwrap();
    cap.wait_local_remap_keys(&[KeyCode::CAPS_LOCK], Duration::from_secs(2));
    // Allow RulesWatcher's 50ms debounce for the rules.ctmt write to settle
    // before exercising timed tap-hold state on `local_chain`.
    thread::sleep(Duration::from_millis(120));

    // 1. Quick tap: CapsLock Press + Release -> Esc Press + Release.
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::CAPS_LOCK,
        state: KeyState::Press,
    });
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::CAPS_LOCK,
        state: KeyState::Release,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    // 2. Timeout hold via capture-thread `on_tick`: hold CapsLock -> LeftCtrl Press after 80ms.
    emit.clear_events();
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::CAPS_LOCK,
        state: KeyState::Press,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    cap.push_idle(IdleEvent::LocalRemapKey {
        code: KeyCode::CAPS_LOCK,
        state: KeyState::Release,
    });
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );

    daemon.shutdown();
}

#[test]
fn go_peer_centers_target_cursor_while_edge_crossing_places_at_edge() {
    let dir = TempDir::new("go-peer-center-cursor");
    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, _screen_ctrl) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "laptop"), 1920, 1080);
    let (mut daemon_target, cap_target, _emit_target, screen_target) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "desktop"), 2560, 1440);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_target.ipc_endpoint(),
        daemon_target.local_addr(),
        None,
        true,
    );

    let mut client_ctrl = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    client_ctrl
        .set_layout("desktop", LayoutRelation::RightOf, "laptop")
        .unwrap();
    cap_ctrl.wait_monitored_edge(Edge::Right, Duration::from_secs(2));

    // Park target's cursor on the far left edge so centering is clearly observable.
    *screen_target.cursor.lock().unwrap() = (0, 120);

    // 1. Explicit focus switch via `go_peer` (entry_edge == None) must call `center_cursor`.
    client_ctrl.go_peer("desktop").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_target.wait_controlled(true, Duration::from_secs(2));

    let centered_rec = screen_target.wait_placement_count(1, Duration::from_secs(2));
    assert!(
        centered_rec.centered && !centered_rec.is_release,
        "go_peer must center cursor on target (got {centered_rec:?})"
    );
    assert_eq!(screen_target.cursor(), (1280, 720));

    // Return focus to laptop.
    client_ctrl.go_home().unwrap();
    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));
    cap_target.wait_controlled(false, Duration::from_secs(2));

    // 2. Crossing the right edge of laptop must call `place_cursor` on target's left edge.
    cap_ctrl.push_idle(IdleEvent::EdgeHit(EdgeHit {
        edge: Edge::Right,
        position: 0.25,
        output_id: 1,
    }));
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_target.wait_controlled(true, Duration::from_secs(2));

    let edge_rec = screen_target.wait_placement_count(2, Duration::from_secs(2));
    assert!(
        !edge_rec.centered && !edge_rec.is_release,
        "edge crossing must call place_cursor rather than center_cursor (got {edge_rec:?})"
    );
    assert_eq!(edge_rec.edge, Edge::Left);
    assert!((edge_rec.position - 0.25).abs() < 1e-6);

    daemon_ctrl.shutdown();
    daemon_target.shutdown();
}

#[test]
fn controlled_pc_go_peer_returns_focus_to_controller() {
    let dir = TempDir::new("controlled-go-peer-return");
    let (mut daemon_ctrl, cap_ctrl, _emit_ctrl, screen_ctrl) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "laptop"), 1920, 1080);
    let (mut daemon_target, cap_target, _emit_target, _screen_target) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "desktop"), 2560, 1440);

    pair_daemons_via_ipc(
        daemon_ctrl.ipc_endpoint(),
        daemon_target.ipc_endpoint(),
        daemon_target.local_addr(),
        None,
        true,
    );

    let mut client_ctrl = IpcClient::connect(daemon_ctrl.ipc_endpoint()).unwrap();
    let mut client_target = IpcClient::connect(daemon_target.ipc_endpoint()).unwrap();

    // Move controller's cursor away from center so release centering is observable.
    *screen_ctrl.cursor.lock().unwrap() = (100, 100);

    // 1. laptop takes control of desktop.
    client_ctrl.go_peer("desktop").unwrap();
    cap_ctrl.wait_grabbed(true, Duration::from_secs(2));
    cap_target.wait_controlled(true, Duration::from_secs(2));

    // 2. desktop targeting itself while controlled is a no-op success.
    client_target.go_peer("desktop").unwrap();
    assert!(cap_target.controlled.load(Ordering::Acquire));

    // 3. desktop targeting its current controller ("laptop") exits controlled mode
    //    and causes laptop to release grab, center its cursor, and return to Local.
    client_target.go_peer("laptop").unwrap();
    cap_target.wait_controlled(false, Duration::from_secs(2));
    cap_ctrl.wait_grabbed(false, Duration::from_secs(2));

    let release_rec = screen_ctrl.wait_placement_count(1, Duration::from_secs(2));
    assert!(
        release_rec.is_release && release_rec.centered,
        "controller must center cursor on controlled PC return (got {release_rec:?})"
    );
    assert_eq!(screen_ctrl.cursor(), (960, 540));

    let status_ctrl = client_ctrl.status().unwrap();
    let focus_ctrl = status_ctrl
        .focus
        .expect("controller status should have focus");
    assert_eq!(focus_ctrl.kind, FocusKind::Local as i32);

    daemon_ctrl.shutdown();
    daemon_target.shutdown();
}

#[test]
fn inject_key_chord_ipc_emits_press_release_sequence_and_validates() {
    let dir = TempDir::new("inject-key-chord");
    let (mut daemon, _cap, emit, _screen) =
        spawn_test_daemon_screen(test_daemon_config(&dir, "laptop"), 1920, 1080);

    let mut client = IpcClient::connect(daemon.ipc_endpoint()).unwrap();

    // 1. Valid chord emits Press in forward order then Release in reverse order.
    client
        .inject_key_chord(vec!["LeftCtrl".into(), "C".into()])
        .unwrap();
    emit.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
    );
    let recorded = emit.emitted.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Press,
            },
            Event::Key {
                code: KeyCode::C,
                state: KeyState::Press,
            },
            Event::Key {
                code: KeyCode::C,
                state: KeyState::Release,
            },
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Release,
            },
        ]
    );

    // 2. Empty, oversized, and unknown-key chords fail with ConfigInvalid and emit nothing.
    emit.clear_events();

    let empty_err = client.inject_key_chord(Vec::new()).unwrap_err();
    assert!(matches!(
        empty_err,
        omniput_ipc::IpcError::ConfigInvalid { .. }
    ));

    let unknown_err = client
        .inject_key_chord(vec!["LeftCtrl".into(), "NotARealKey".into()])
        .unwrap_err();
    assert!(matches!(
        unknown_err,
        omniput_ipc::IpcError::ConfigInvalid { .. }
    ));

    let too_many_err = client.inject_key_chord(vec!["A".into(); 9]).unwrap_err();
    assert!(matches!(
        too_many_err,
        omniput_ipc::IpcError::ConfigInvalid { .. }
    ));

    // Give the emit thread a brief window to ensure no stray events were queued.
    thread::sleep(Duration::from_millis(50));
    assert!(
        emit.emitted.lock().unwrap().is_empty(),
        "invalid chords must not emit any key events"
    );

    daemon.shutdown();
}
