use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::net::{SocketAddr, UdpSocket};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use omniput_backend::{
    CaptureBackend, CaptureSession, Edge, EdgeHit, EdgeMonitor, EmitBackend, GrabGuard,
    GrabRelease, IdleEvent,
};
use omniput_config::{MANAGED_STATE_HEADER, parse_managed_state, parse_user_config};
use omniput_core::{CoreDaemon, DaemonConfig};
use omniput_ipc::{IpcClient, IpcEndpoint, IpcSubscription};
use omniput_net::{DisconnectKind, NetConfig, NetEvent, NetNode, TimingConfig, TrustStore};
use omniput_proto::ipc_wire::ipc::{
    AcceptPairingRequest, GoPeerRequest, LayoutRelation, RemovePeerRequest, RespondPairingRequest,
    StartPairingRequest, StatusResponse, client_message, daemon_response, ipc_event,
};
use omniput_proto::{Event, KeyCode, KeyState};
use thiserror::Error;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let s = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omniput-group-test-{tag}-{}-{s}",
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
}

impl FakeCaptureState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            idle_queue: Mutex::new(VecDeque::new()),
            raw_queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            grabbed: AtomicBool::new(false),
        })
    }

    fn wait_grabbed(&self, expected: bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.grabbed.load(Ordering::Acquire) != expected {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grabbed={expected}"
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

    fn set_release_cursor_hint(&mut self, _edge: Edge, _position: f64) {}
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
        Ok(GrabGuard::new(FakeCaptureSession {
            shared: Arc::clone(&self.shared),
            released: false,
        }))
    }
}

impl EdgeMonitor for FakeCaptureBackend {
    type Error = FakeError;

    fn set_monitored_edges(&mut self, _edges: &[Edge]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn set_controlled_mode(
        &mut self,
        _state: omniput_backend::ControlledState,
    ) -> Result<(), Self::Error> {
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
    wake: Condvar,
}

impl FakeEmitState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            emitted: Mutex::new(Vec::new()),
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
}

struct FakeEmitBackend {
    shared: Arc<FakeEmitState>,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

impl EmitBackend for FakeEmitBackend {
    type Error = FakeError;

    fn place_cursor(&mut self, _edge: Edge, _position: f64) -> Result<(), Self::Error> {
        Ok(())
    }

    fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
        self.shared.emitted.lock().unwrap().push(event);
        self.shared.wake.notify_all();
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), Self::Error> {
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
                r"\\.\pipe\omniput-grp-test-{name}-{}-{}",
                std::process::id(),
                dir.0.file_name().unwrap().to_string_lossy()
            ))
        }
    };

    let cfg_path = dir.0.join(format!("{name}.config.ctmt"));
    let user_cfg_src = format!("// untouched user comment for {name}\ndevice_name: \"{name}\"\n");
    fs::write(&cfg_path, &user_cfg_src).unwrap();
    let user_config = parse_user_config(Some(&cfg_path), &user_cfg_src).unwrap();

    DaemonConfig {
        device_name: name.to_string(),
        net,
        user_config,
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
        || Ok(omniput_backend::StaticPointerEnvironmentReader::default()),
    )
    .unwrap();
    (daemon, cap, emit)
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

fn pair_daemons_via_ipc(a_ep: &IpcEndpoint, b_ep: &IpcEndpoint, b_addr: SocketAddr) {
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

    let (id_a, code_a) = match wait_ipc_event(&sub_a, Duration::from_secs(3), |k| {
        matches!(k, ipc_event::Kind::PairingRequested(_))
    }) {
        ipc_event::Kind::PairingRequested(req) => (req.pairing_id, req.code),
        _ => unreachable!(),
    };
    assert_eq!(id_a, start_resp.pairing_id);

    let (id_b, code_b) = match wait_ipc_event(&sub_b, Duration::from_secs(3), |k| {
        matches!(k, ipc_event::Kind::PairingRequested(_))
    }) {
        ipc_event::Kind::PairingRequested(req) => (req.pairing_id, req.code),
        _ => unreachable!(),
    };
    assert_eq!(code_a, code_b);

    client_a
        .request(client_message::Kind::RespondPairing(
            RespondPairingRequest {
                pairing_id: id_a,
                accept: true,
            },
        ))
        .unwrap();
    client_b
        .request(client_message::Kind::RespondPairing(
            RespondPairingRequest {
                pairing_id: id_b,
                accept: true,
            },
        ))
        .unwrap();

    wait_ipc_event(&sub_a, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::PairingSucceeded(_))
    });
    wait_ipc_event(&sub_b, Duration::from_secs(3), |ev| {
        matches!(ev, ipc_event::Kind::PairingSucceeded(_))
    });
    wait_ipc_event(
        &sub_a,
        Duration::from_secs(3),
        |ev| matches!(ev, ipc_event::Kind::PeerChanged(p) if p.connected),
    );
    wait_ipc_event(
        &sub_b,
        Duration::from_secs(3),
        |ev| matches!(ev, ipc_event::Kind::PeerChanged(p) if p.connected),
    );
}

fn get_status(ep: &IpcEndpoint) -> StatusResponse {
    IpcClient::connect(ep).unwrap().status().unwrap()
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(pred(), "timed out: {msg}");
}

#[test]
fn three_daemon_group_trust_sync_catchup_concurrency_removal_and_security() {
    let dir = TempDir::new("full-p6b");
    let cfg_a = test_daemon_config(&dir, "laptop");
    let cfg_b = test_daemon_config(&dir, "desktop");
    let cfg_c = test_daemon_config(&dir, "server");

    let cfg_a_path = cfg_a.config_path.clone().unwrap();
    let cfg_b_path = cfg_b.config_path.clone().unwrap();
    let cfg_c_path = cfg_c.config_path.clone().unwrap();
    let orig_a_cfg = fs::read_to_string(&cfg_a_path).unwrap();
    let orig_b_cfg = fs::read_to_string(&cfg_b_path).unwrap();
    let orig_c_cfg = fs::read_to_string(&cfg_c_path).unwrap();

    let (mut daemon_a, cap_a, _emit_a) = spawn_test_daemon(cfg_a);
    let (mut daemon_b, _cap_b, _emit_b) = spawn_test_daemon(cfg_b);
    let (mut daemon_c, _cap_c, emit_c) = spawn_test_daemon(cfg_c.clone());

    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    let ep_c = daemon_c.ipc_endpoint().clone();

    // 1. A pairs with B.
    pair_daemons_via_ipc(&ep_a, &ep_b, daemon_b.local_addr());

    // Subscribe on A and B before B pairs with C so we observe join notifications on both.
    let sub_a = IpcClient::connect(&ep_a).unwrap().subscribe().unwrap();
    let sub_b = IpcClient::connect(&ep_b).unwrap().subscribe().unwrap();

    // 2. B pairs with C -> A trusts C without pairing, A & C connect via KK, A & B emit joined event.
    pair_daemons_via_ipc(&ep_b, &ep_c, daemon_c.local_addr());

    let joined_a = wait_ipc_event(&sub_a, Duration::from_secs(3), |k| {
        matches!(k, ipc_event::Kind::GroupMemberJoined(_))
    });
    let joined_b = wait_ipc_event(&sub_b, Duration::from_secs(3), |k| {
        matches!(k, ipc_event::Kind::GroupMemberJoined(_))
    });
    assert!(matches!(
        joined_a,
        ipc_event::Kind::GroupMemberJoined(ev)
            if ev.peer_name == "server" && ev.introduced_by_name == "desktop"
    ));
    assert!(matches!(
        joined_b,
        ipc_event::Kind::GroupMemberJoined(ev)
            if ev.peer_name == "server" && ev.introduced_by_name == "desktop"
    ));

    // Wait for A and C to establish direct Noise KK session.
    wait_until(
        Duration::from_secs(4),
        || {
            let st_a = get_status(&ep_a);
            let st_c = get_status(&ep_c);
            st_a.peers
                .iter()
                .any(|p| p.name == "server" && p.connected && p.introduced_by_name == "desktop")
                && st_c.peers.iter().any(|p| p.name == "laptop" && p.connected)
        },
        "A and C should connect directly via Noise KK",
    );

    let st_a = get_status(&ep_a);
    let st_b = get_status(&ep_b);
    assert!(!st_a.group_id.is_empty());
    assert_eq!(st_a.group_id, st_b.group_id);
    assert!(
        st_a.notices
            .iter()
            .any(|n| n.kind == "joined" && n.peer_name == "server" && n.actor_name == "desktop")
    );
    assert!(
        st_b.notices
            .iter()
            .any(|n| n.kind == "joined" && n.peer_name == "server" && n.actor_name == "desktop")
    );

    // Verify A can send input directly to C over the KK session.
    let mut client_a = IpcClient::connect(&ep_a).unwrap();
    client_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "server".into(),
        }))
        .unwrap();
    cap_a.wait_grabbed(true, Duration::from_secs(2));
    cap_a.raw_queue.lock().unwrap().push_back(Event::Key {
        code: KeyCode::G,
        state: KeyState::Press,
    });
    cap_a.wake.notify_all();
    emit_c.wait_for_event(
        |e| {
            *e == Event::Key {
                code: KeyCode::G,
                state: KeyState::Press,
            }
        },
        Duration::from_secs(2),
    );
    client_a.go_home().unwrap();
    cap_a.wait_grabbed(false, Duration::from_secs(2));

    // 3. Layout change on C reaches A and B and is persisted in state.ctmt.
    let mut client_c = IpcClient::connect(&ep_c).unwrap();
    client_c
        .set_layout("laptop", LayoutRelation::LeftOf, "desktop")
        .unwrap();
    client_c
        .set_layout("server", LayoutRelation::RightOf, "desktop")
        .unwrap();

    wait_until(
        Duration::from_secs(3),
        || {
            let sa = get_status(&ep_a);
            let sb = get_status(&ep_b);
            let sc = get_status(&ep_c);
            sa.adjacencies.len() == 2
                && sa.adjacencies == sb.adjacencies
                && sb.adjacencies == sc.adjacencies
        },
        "layout change on C should reach A and B",
    );

    for name in ["laptop", "desktop", "server"] {
        let src = fs::read_to_string(dir.0.join(format!("{name}.state.ctmt"))).unwrap();
        assert!(src.starts_with(MANAGED_STATE_HEADER));
        let st = parse_managed_state(None, &src).unwrap();
        assert_eq!(st.adjacencies.len(), 2);
    }

    // 4. C goes offline, A changes layout, C reconnects and catches up.
    drop(client_c);
    daemon_c.shutdown();
    wait_until(
        Duration::from_secs(3),
        || {
            get_status(&ep_a)
                .peers
                .iter()
                .any(|p| p.name == "server" && !p.connected)
        },
        "A should observe C offline",
    );

    client_a
        .set_layout("server", LayoutRelation::Above, "desktop")
        .unwrap();

    // Restart C from its persisted state.ctmt and trust.ctmt.
    let (mut daemon_c2, _cap_c2, _emit_c2) = spawn_test_daemon(cfg_c);
    let ep_c2 = daemon_c2.ipc_endpoint().clone();
    wait_until(
        Duration::from_secs(4),
        || {
            let sc = get_status(&ep_c2);
            let sa = get_status(&ep_a);
            sc.adjacencies == sa.adjacencies
                && sc
                    .adjacencies
                    .iter()
                    .any(|a| a.first == "server" && a.second == "desktop")
        },
        "C should reconnect via KK and catch up on A's layout change",
    );
    let c_state_after_catchup = parse_managed_state(
        None,
        &fs::read_to_string(dir.0.join("server.state.ctmt")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        c_state_after_catchup.adjacencies,
        parse_managed_state(
            None,
            &fs::read_to_string(dir.0.join("laptop.state.ctmt")).unwrap()
        )
        .unwrap()
        .adjacencies
    );

    // 5. Concurrent edits on A and B to the same layout entry -> A, B, C converge to identical result.
    let barrier = Arc::new(Barrier::new(2));
    let ep_a_t = ep_a.clone();
    let ep_b_t = ep_b.clone();
    let bar_a = Arc::clone(&barrier);
    let bar_b = Arc::clone(&barrier);

    let th_a = thread::spawn(move || {
        let mut cli = IpcClient::connect(&ep_a_t).unwrap();
        bar_a.wait();
        cli.set_layout("desktop", LayoutRelation::LeftOf, "laptop")
            .unwrap();
    });
    let th_b = thread::spawn(move || {
        let mut cli = IpcClient::connect(&ep_b_t).unwrap();
        bar_b.wait();
        cli.set_layout("desktop", LayoutRelation::Above, "laptop")
            .unwrap();
    });
    th_a.join().unwrap();
    th_b.join().unwrap();

    wait_until(
        Duration::from_secs(4),
        || {
            let sa = get_status(&ep_a).adjacencies;
            let sb = get_status(&ep_b).adjacencies;
            let sc = get_status(&ep_c2).adjacencies;
            sa == sb && sb == sc && !sa.is_empty()
        },
        "A, B, and C should converge after concurrent layout edits",
    );

    let state_a_conv = parse_managed_state(
        None,
        &fs::read_to_string(dir.0.join("laptop.state.ctmt")).unwrap(),
    )
    .unwrap();
    let state_b_conv = parse_managed_state(
        None,
        &fs::read_to_string(dir.0.join("desktop.state.ctmt")).unwrap(),
    )
    .unwrap();
    let state_c_conv = parse_managed_state(
        None,
        &fs::read_to_string(dir.0.join("server.state.ctmt")).unwrap(),
    )
    .unwrap();
    assert_eq!(state_a_conv.adjacencies, state_b_conv.adjacencies);
    assert_eq!(state_b_conv.adjacencies, state_c_conv.adjacencies);

    // 6. Non-member D cannot connect via KK or inject state into A or B.
    let before_rogue_adj = get_status(&ep_a).adjacencies;
    let d_trust = TrustStore::load_or_create(dir.0.join("rogue.trust.ctmt"), "rogue").unwrap();
    let (mut rogue_d, rx_d) = NetNode::bind(NetConfig::loopback("rogue"), d_trust).unwrap();
    let fp_a = daemon_a.local_fingerprint();
    let pk_a_hex = TrustStore::load(dir.0.join("server.trust.ctmt"))
        .unwrap()
        .get_peer(&fp_a)
        .unwrap()
        .public_key;
    rogue_d
        .upsert_trusted_peer(
            "laptop".into(),
            pk_a_hex,
            omniput_config::TrustScope::Direct,
            None,
            Some(daemon_a.local_addr()),
        )
        .unwrap();
    rogue_d.connect_peer(&fp_a, daemon_a.local_addr()).unwrap();
    let deadline_d = Instant::now() + Duration::from_secs(2);
    loop {
        let rem = deadline_d.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "expected rogue KK handshake rejection");
        match rx_d.recv_timeout(rem).unwrap() {
            NetEvent::PeerDisconnected {
                peer,
                kind: DisconnectKind::Error,
                ..
            } if peer == fp_a => break,
            NetEvent::PeerConnected { peer, .. } if peer == fp_a => {
                panic!("non-member D must never connect via KK")
            }
            _ => {}
        }
    }
    // Also send a raw bogus Control frame to A's UDP port.
    let raw_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let _ = raw_udp.send_to(
        &[1, 0x04, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xAA],
        daemon_a.local_addr(),
    );
    thread::sleep(Duration::from_millis(50));
    assert_eq!(get_status(&ep_a).adjacencies, before_rogue_adj);
    rogue_d.shutdown();

    // Save C's trust store before removal so we can prove C's old keys are refused afterwards.
    let c_trust_backup = dir.0.join("server-backup.trust.ctmt");
    fs::copy(dir.0.join("server.trust.ctmt"), &c_trust_backup).unwrap();
    let a_addr = daemon_a.local_addr();
    let b_addr = daemon_b.local_addr();
    let fp_b = daemon_b.local_fingerprint();

    // 7. `remove server` on A -> B drops C, C is told, and C can no longer connect to A or B.
    let sub_b2 = IpcClient::connect(&ep_b).unwrap().subscribe().unwrap();
    let sub_c2 = IpcClient::connect(&ep_c2).unwrap().subscribe().unwrap();

    client_a
        .request(client_message::Kind::RemovePeer(RemovePeerRequest {
            target: "server".into(),
        }))
        .unwrap();

    let rem_b = wait_ipc_event(&sub_b2, Duration::from_secs(3), |k| {
        matches!(k, ipc_event::Kind::GroupMemberRemoved(_))
    });
    assert!(matches!(
        rem_b,
        ipc_event::Kind::GroupMemberRemoved(ev) if ev.peer_name == "server" && !ev.is_self
    ));

    let rem_c = wait_ipc_event(&sub_c2, Duration::from_secs(3), |k| {
        matches!(k, ipc_event::Kind::GroupMemberRemoved(_))
    });
    assert!(matches!(
        rem_c,
        ipc_event::Kind::GroupMemberRemoved(ev) if ev.is_self
    ));

    wait_until(
        Duration::from_secs(3),
        || {
            let sa = get_status(&ep_a);
            let sb = get_status(&ep_b);
            let sc = get_status(&ep_c2);
            !sa.peers.iter().any(|p| p.name == "server")
                && !sb.peers.iter().any(|p| p.name == "server")
                && sc.peers.is_empty()
                && sc.notices.iter().any(|n| n.kind == "removed")
        },
        "A and B should drop C and C should leave group with notice",
    );

    // Prove C's old keypair can no longer connect to A or B via Noise KK.
    let (mut ex_c, rx_ex_c) = NetNode::bind(
        NetConfig::loopback("server"),
        TrustStore::load(c_trust_backup).unwrap(),
    )
    .unwrap();
    ex_c.connect_peer(&fp_a, a_addr).unwrap();
    ex_c.connect_peer(&fp_b, b_addr).unwrap();
    let mut rejected_a = false;
    let mut rejected_b = false;
    let dl = Instant::now() + Duration::from_secs(3);
    while !(rejected_a && rejected_b) {
        let rem = dl.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for A and B to reject removed C"
        );
        match rx_ex_c.recv_timeout(rem).unwrap() {
            NetEvent::PeerDisconnected {
                peer,
                kind: DisconnectKind::Error,
                ..
            } => {
                if peer == fp_a {
                    rejected_a = true;
                } else if peer == fp_b {
                    rejected_b = true;
                }
            }
            NetEvent::PeerConnected { peer, .. } => {
                panic!("removed PC C must not connect to {peer}");
            }
            _ => {}
        }
    }
    ex_c.shutdown();

    // 8. User config files are strictly untouched.
    assert_eq!(fs::read_to_string(&cfg_a_path).unwrap(), orig_a_cfg);
    assert_eq!(fs::read_to_string(&cfg_b_path).unwrap(), orig_b_cfg);
    assert_eq!(fs::read_to_string(&cfg_c_path).unwrap(), orig_c_cfg);

    daemon_a.shutdown();
    daemon_b.shutdown();
    daemon_c2.shutdown();
}

#[test]
fn partitioned_concurrent_edits_converge_across_three_daemons() {
    let dir = TempDir::new("partition-conv");
    let (mut daemon_a, _, _) = spawn_test_daemon(test_daemon_config(&dir, "laptop"));
    let (mut daemon_b, _, _) = spawn_test_daemon(test_daemon_config(&dir, "desktop"));
    let (mut daemon_c, _, _) = spawn_test_daemon(test_daemon_config(&dir, "server"));

    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    let ep_c = daemon_c.ipc_endpoint().clone();

    // Relay between A and B so we can simulate a network partition during concurrent edits.
    let relay_a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let relay_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let relay_a_addr = relay_a.local_addr().unwrap();
    let b_addr = daemon_b.local_addr();
    let partition_ab = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let a_addr_slot = Arc::new(Mutex::new(None::<SocketAddr>));

    let fwd_b = relay_b.try_clone().unwrap();
    let fwd_a = relay_a.try_clone().unwrap();
    let t1 = {
        let part = Arc::clone(&partition_ab);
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
                    if !part.load(Ordering::Acquire) {
                        let _ = fwd_b.send_to(&buf[..n], b_addr);
                    }
                }
            }
        })
    };
    let t2 = {
        let part = Arc::clone(&partition_ab);
        let stop = Arc::clone(&stop);
        let a_slot = Arc::clone(&a_addr_slot);
        thread::spawn(move || {
            relay_b
                .set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut buf = [0u8; 4096];
            while !stop.load(Ordering::Acquire) {
                if let Ok((n, _)) = relay_b.recv_from(&mut buf)
                    && !part.load(Ordering::Acquire)
                    && let Some(a_addr) = *a_slot.lock().unwrap()
                {
                    let _ = fwd_a.send_to(&buf[..n], a_addr);
                }
            }
        })
    };

    pair_daemons_via_ipc(&ep_a, &ep_b, relay_a_addr);
    pair_daemons_via_ipc(&ep_b, &ep_c, daemon_c.local_addr());

    wait_until(
        Duration::from_secs(4),
        || {
            get_status(&ep_a)
                .peers
                .iter()
                .any(|p| p.name == "server" && p.connected)
        },
        "A and C should connect",
    );

    // Take C offline and partition A<->B so A and B edit independently with zero communication.
    daemon_c.shutdown();
    partition_ab.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(50));

    let mut cli_a = IpcClient::connect(&ep_a).unwrap();
    let mut cli_b = IpcClient::connect(&ep_b).unwrap();
    cli_a
        .set_layout("laptop", LayoutRelation::LeftOf, "desktop")
        .unwrap();
    cli_b
        .set_layout("laptop", LayoutRelation::Above, "desktop")
        .unwrap();

    // Heal partition and bring C back online -> all three converge deterministically.
    partition_ab.store(false, Ordering::Release);
    let (mut daemon_c2, _, _) = spawn_test_daemon(test_daemon_config(&dir, "server"));
    let ep_c2 = daemon_c2.ipc_endpoint().clone();

    wait_until(
        Duration::from_secs(5),
        || {
            let sa = get_status(&ep_a).adjacencies;
            let sb = get_status(&ep_b).adjacencies;
            let sc = get_status(&ep_c2).adjacencies;
            sa.len() == 1 && sa == sb && sb == sc
        },
        "A, B, and C must converge to the exact same layout after healing partition",
    );

    stop.store(true, Ordering::Release);
    let _ = t1.join();
    let _ = t2.join();
    daemon_a.shutdown();
    daemon_b.shutdown();
    daemon_c2.shutdown();
}
