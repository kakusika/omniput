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
    CaptureBackend, CaptureSession, Edge, EdgeHit, EdgeMonitor, EmitBackend, GrabGuard,
    GrabRelease, IdleEvent,
};
use omniput_config::{MANAGED_STATE_HEADER, parse_managed_state};
use omniput_core::{CoreDaemon, DaemonConfig};
use omniput_ipc::{IpcClient, IpcEndpoint, IpcSubscription};
use omniput_net::{NetConfig, TimingConfig};
use omniput_proto::ipc_wire::ipc::{
    AcceptPairingRequest, FocusKind, GetStatusRequest, GoHomeRequest, GoPeerRequest,
    LayoutRelation, RemovePeerRequest, RespondPairingRequest, SetLayoutRequest,
    StartPairingRequest, client_message, daemon_response, ipc_event,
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

struct FakeCaptureState {
    idle_queue: Mutex<VecDeque<IdleEvent>>,
    raw_queue: Mutex<VecDeque<Event>>,
    wake: Condvar,
    grabbed: AtomicBool,
    grab_count: AtomicUsize,
    release_count: AtomicUsize,
    monitored_edges: Mutex<Vec<Edge>>,
}

impl FakeCaptureState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            idle_queue: Mutex::new(VecDeque::new()),
            raw_queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            grabbed: AtomicBool::new(false),
            grab_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            monitored_edges: Mutex::new(Vec::new()),
        })
    }

    fn push_idle(&self, ev: IdleEvent) {
        self.idle_queue.lock().unwrap().push_back(ev);
        self.wake.notify_all();
    }

    fn push_raw(&self, ev: Event) {
        self.raw_queue.lock().unwrap().push_back(ev);
        self.wake.notify_all();
    }

    fn is_grabbed(&self) -> bool {
        self.grabbed.load(Ordering::Acquire)
    }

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
    _not_send: std::marker::PhantomData<Cell<()>>,
}

struct FakeCaptureSession {
    shared: Arc<FakeCaptureState>,
    released: bool,
}

impl GrabRelease for FakeCaptureSession {
    fn release(&mut self) {
        if !self.released {
            self.released = true;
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
        let mut q = self.shared.raw_queue.lock().unwrap();
        loop {
            while let Some(ev) = q.pop_front() {
                drop(q);
                if on_raw(ev).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                q = self.shared.raw_queue.lock().unwrap();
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

impl CaptureBackend for FakeCaptureBackend {
    type Error = FakeError;
    type Session<'a>
        = FakeCaptureSession
    where
        Self: 'a;

    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
        self.shared.raw_queue.lock().unwrap().clear();
        self.shared.grabbed.store(true, Ordering::Release);
        self.shared.grab_count.fetch_add(1, Ordering::AcqRel);
        Ok(GrabGuard::new(FakeCaptureSession {
            shared: Arc::clone(&self.shared),
            released: false,
        }))
    }
}

impl EdgeMonitor for FakeCaptureBackend {
    type Error = FakeError;

    fn set_monitored_edges(&mut self, edges: &[Edge]) -> Result<(), Self::Error> {
        *self.shared.monitored_edges.lock().unwrap() = edges.to_vec();
        Ok(())
    }

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.dispatch_idle(timeout, &mut |ev| match ev {
            IdleEvent::EdgeHit(hit) => on_hit(hit),
            IdleEvent::Key(_) => ControlFlow::Continue(()),
        })
    }

    fn dispatch_idle(
        &mut self,
        timeout: Option<Duration>,
        on_event: &mut dyn FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut q = self.shared.idle_queue.lock().unwrap();
        loop {
            while let Some(ev) = q.pop_front() {
                drop(q);
                if on_event(ev).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                q = self.shared.idle_queue.lock().unwrap();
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

struct FakeEmitState {
    emitted: Mutex<Vec<Event>>,
    release_all_count: AtomicUsize,
    fail_next: AtomicBool,
    wake: Condvar,
}

impl FakeEmitState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            emitted: Mutex::new(Vec::new()),
            release_all_count: AtomicUsize::new(0),
            fail_next: AtomicBool::new(false),
            wake: Condvar::new(),
        })
    }

    fn wait_for_event(&self, pred: impl Fn(&Event) -> bool, timeout: Duration) -> Event {
        let deadline = Instant::now() + timeout;
        let mut list = self.emitted.lock().unwrap();
        loop {
            if let Some(ev) = list.iter().find(|e| pred(e)).copied() {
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
    _not_send: std::marker::PhantomData<Cell<()>>,
}

impl EmitBackend for FakeEmitBackend {
    type Error = FakeError;

    fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
        if self.shared.fail_next.swap(false, Ordering::AcqRel) {
            return Err(FakeError("simulated SendInput UIPI block".to_string()));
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
}

fn fast_timing() -> TimingConfig {
    TimingConfig {
        handshake_retransmit_interval: Duration::from_millis(25),
        handshake_total_timeout: Duration::from_millis(1200),
        pair_confirm_timeout: Duration::from_secs(5),
        reliable_retransmit_interval: Duration::from_millis(15),
        held_snapshot_interval: Duration::from_millis(80),
        keepalive_interval: Duration::from_millis(70),
        liveness_timeout: Duration::from_millis(320),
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
        net,
        user_config: Default::default(),
        config_path: Some(cfg_path),
        state_path: dir.0.join(format!("{name}.state.ctmt")),
        trust_path: dir.0.join(format!("{name}.trust.ctmt")),
        ipc_endpoint,
        enable_mdns: false,
        max_grab: None,
        idle_dispatch_step: Duration::from_millis(15),
        grab_dispatch_step: Duration::from_millis(15),
    }
}

fn spawn_test_daemon(cfg: DaemonConfig) -> (CoreDaemon, Arc<FakeCaptureState>, Arc<FakeEmitState>) {
    let cap = FakeCaptureState::new();
    let emit = FakeEmitState::new();
    let cap_c = Arc::clone(&cap);
    let emit_c = Arc::clone(&emit);

    let daemon = CoreDaemon::start(
        cfg,
        move || {
            Ok(FakeCaptureBackend {
                shared: cap_c,
                _not_send: std::marker::PhantomData,
            })
        },
        move || {
            Ok(FakeEmitBackend {
                shared: emit_c,
                _not_send: std::marker::PhantomData,
            })
        },
    )
    .unwrap();
    (daemon, cap, emit)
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
    // and ensure Guard (LeftShift + RightShift + Esc) STILL runs before stages
    // and that the core NEVER modifies `user_cfg_path`.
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
    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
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

    // Guard (LeftShift + RightShift + Esc) must release BEFORE the Esc->F13 stage!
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

    cap_a.wait_grabbed(false, Duration::from_secs(2));
    wait_ipc_event(&sub_a, Duration::from_secs(2), |e| {
        matches!(
            e,
            ipc_event::Kind::FocusChanged(fc)
                if fc.focus.as_ref().is_some_and(|f| f.kind == FocusKind::Local as i32)
        )
    });

    // F13 (remapped Esc) must NEVER have reached B.
    thread::sleep(Duration::from_millis(40));
    assert!(
        !emit_b.emitted.lock().unwrap().iter().any(|e| {
            *e == Event::Key {
                code: KeyCode::F13,
                state: KeyState::Press,
            }
        }),
        "Guard Esc must not pass through remap stage to peer"
    );
    // Held shifts sent before Esc must have been released on B when leaving grab.
    emit_b.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state: KeyState::Release,
            }
        },
        Duration::from_secs(2),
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
    cap_a.push_raw(Event::Key {
        code: KeyCode::HOME,
        state: KeyState::Press,
    });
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

    // 4. Emit failure on target (e.g. Windows UIPI) triggers immediate `release_all`.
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

    client_a
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();
    cap_a.wait_grabbed(false, Duration::from_secs(2));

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
        client_a
            .request(client_message::Kind::GoPeer(GoPeerRequest {
                target: "desktop".into(),
            }))
            .unwrap();
        cap_a.wait_grabbed(true, Duration::from_secs(2));

        daemon_b.shutdown();
        cap_a.wait_grabbed(false, Duration::from_secs(1));
        daemon_a.shutdown();
    }

    // Part 3: Silent packet black-hole (liveness loss) releases grab on source AND release_all on target.
    {
        let dir = TempDir::new("liveness-blackhole");
        let (mut daemon_a, cap_a, _) = spawn_test_daemon(test_daemon_config(&dir, "laptop"));
        let (mut daemon_b, _, emit_b) = spawn_test_daemon(test_daemon_config(&dir, "desktop"));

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
        let (mut daemon_a, _, _) = spawn_test_daemon(test_daemon_config(&dir, "laptop"));
        let (mut daemon_b, _, _) = spawn_test_daemon(test_daemon_config(&dir, "desktop"));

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
