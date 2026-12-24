//! End-to-end tests for P9a generic module infrastructure across
//! `omniput-core`, `omniput-ipc`, `omniput-net`, `omniput-config`, and
//! `omniput-module-sdk`.

use std::fs;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use omniput_backend::{
    BackendError, CaptureBackend, CaptureSession, ControlledState, Edge, EdgeGate, EdgeHit,
    EdgeMonitor, EmitBackend, ErrorClass, GrabGuard, GrabRelease, IdleEvent, ReleaseCursorHint,
    StaticPointerEnvironmentReader,
};
use omniput_config::{load_layered_user_config, render_module_section_value};
use omniput_core::{CoreDaemon, DaemonConfig};
use omniput_ipc::{IpcClient, IpcEndpoint, IpcEventReceiver};
use omniput_module_sdk::{
    BlobOutcome, ConfigLayerSource, ConnectionState, FocusChangeReason as SdkFocusReason,
    ModuleClient, ModuleConfigSection, ModuleError, ModuleEvent, ModuleOptions,
    ModuleValidationError, ReconnectPolicy,
};
use omniput_net::{NetConfig, TimingConfig};
use omniput_proto::Event;
use omniput_proto::ipc_wire::ipc::{
    AcceptPairingRequest, ConfigValueSource, FocusChangeReason, GoHomeRequest, GoPeerRequest,
    ModuleConfigLayer, ModuleConfigSection as ProtoModuleSection, RespondPairingRequest,
    SetPointerSpeedRequest, StartPairingRequest, client_message, daemon_response, ipc_event,
};
use serde::Deserialize;
use thiserror::Error;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let s = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omniput-mod-infra-{tag}-{}-{s}",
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
struct DummyError(String);

impl BackendError for DummyError {
    fn classify(&self) -> ErrorClass {
        ErrorClass::Transient
    }
}

struct DummySession;

impl GrabRelease for DummySession {
    fn release(&mut self) {}
}

impl CaptureSession for DummySession {
    type Error = DummyError;

    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        _on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        thread::sleep(
            timeout
                .unwrap_or(Duration::from_millis(10))
                .min(Duration::from_millis(10)),
        );
        Ok(ControlFlow::Continue(()))
    }

    fn set_release_cursor_hint(&mut self, _hint: ReleaseCursorHint) {}
}

struct DummyCapture {
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl CaptureBackend for DummyCapture {
    type Error = DummyError;
    type Session<'a>
        = DummySession
    where
        Self: 'a;

    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
        Ok(GrabGuard::new(DummySession))
    }
}

impl EdgeMonitor for DummyCapture {
    type Error = DummyError;

    fn set_gates(&mut self, _gates: &[EdgeGate]) -> Result<(), Self::Error> {
        Ok(())
    }

    fn set_controlled_mode(&mut self, _state: ControlledState) -> Result<(), Self::Error> {
        Ok(())
    }

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        _on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        thread::sleep(
            timeout
                .unwrap_or(Duration::from_millis(10))
                .min(Duration::from_millis(10)),
        );
        Ok(ControlFlow::Continue(()))
    }

    fn dispatch_idle(
        &mut self,
        timeout: Option<Duration>,
        _on_event: &mut dyn FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        thread::sleep(
            timeout
                .unwrap_or(Duration::from_millis(10))
                .min(Duration::from_millis(10)),
        );
        Ok(ControlFlow::Continue(()))
    }
}

struct DummyEmit {
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl EmitBackend for DummyEmit {
    type Error = DummyError;

    fn place_cursor(&mut self, _edge: Edge, _x: i32, _y: i32) -> Result<(), Self::Error> {
        Ok(())
    }

    fn emit(&mut self, _event: Event) -> Result<(), Self::Error> {
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn fast_timing() -> TimingConfig {
    TimingConfig {
        handshake_retransmit_interval: Duration::from_millis(40),
        handshake_total_timeout: Duration::from_secs(3),
        pair_confirm_timeout: Duration::from_secs(3),
        reliable_retransmit_interval: Duration::from_millis(30),
        held_snapshot_interval: Duration::from_millis(150),
        keepalive_interval: Duration::from_millis(100),
        liveness_timeout: omniput_net::DEFAULT_LIVENESS_TIMEOUT,
    }
}

fn test_ipc_ep(dir: &TempDir, name: &str) -> IpcEndpoint {
    #[cfg(unix)]
    {
        IpcEndpoint::from_path(dir.0.join("ipc").join(format!("{name}.sock")))
    }
    #[cfg(target_os = "windows")]
    {
        IpcEndpoint::from_path(format!(
            r"\\.\pipe\omniput-modinfra-{name}-{}-{}",
            std::process::id(),
            dir.0.file_name().unwrap().to_string_lossy()
        ))
    }
}

fn daemon_cfg(dir: &TempDir, name: &str) -> DaemonConfig {
    let mut net = NetConfig::loopback(name);
    net.timing = fast_timing();
    DaemonConfig {
        device_name: name.to_string(),
        name_overridden: false,
        listen_overridden: false,
        net,
        user_config: Default::default(),
        user_config_provenance: Default::default(),
        base_config_paths: Vec::new(),
        config_path: Some(dir.0.join(format!("{name}.config.ctmt"))),
        state_path: dir.0.join(format!("{name}.state.ctmt")),
        trust_path: dir.0.join(format!("{name}.trust.ctmt")),
        ipc_endpoint: test_ipc_ep(dir, name),
        enable_mdns: false,
        max_grab: None,
        idle_dispatch_step: Duration::from_millis(10),
        grab_dispatch_step: Duration::from_millis(10),
        logger: Default::default(),
        clock: omniput_core::daemon::default_platform_clock(),
        network_watcher: omniput_core::net_watch::NetworkWatcherSource::Disabled,
        on_fatal: None,
        on_shutdown: None,
    }
}

fn spawn_daemon(cfg: DaemonConfig) -> CoreDaemon {
    CoreDaemon::start(
        cfg,
        || {
            Ok(DummyCapture {
                _not_send: std::marker::PhantomData,
            })
        },
        || {
            Ok(DummyEmit {
                _not_send: std::marker::PhantomData,
            })
        },
        || Ok(StaticPointerEnvironmentReader::default()),
    )
    .unwrap()
}

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(15),
        max_delay: Duration::from_millis(60),
    }
}

fn pair_daemons(a_ep: &IpcEndpoint, b_ep: &IpcEndpoint, b_addr: SocketAddr) {
    let (_wa, ev_a) = IpcClient::connect(a_ep)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();
    let (_wb, ev_b) = IpcClient::connect(b_ep)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();

    let mut cb = IpcClient::connect(b_ep).unwrap();
    cb.request(client_message::Kind::AcceptPairing(AcceptPairingRequest {
        duration_secs: 60,
    }))
    .unwrap();

    let mut ca = IpcClient::connect(a_ep).unwrap();
    let daemon_response::Result::StartPairing(start) = ca
        .request(client_message::Kind::StartPairing(StartPairingRequest {
            target: b_addr.to_string(),
        }))
        .unwrap()
    else {
        panic!("expected StartPairing");
    };

    let wait_req = |rx: &IpcEventReceiver| loop {
        let ev = rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        if let Some(ipc_event::Kind::PairingRequested(req)) = ev.kind {
            return (req.pairing_id, req.code);
        }
    };
    let (id_a, code_a) = wait_req(&ev_a);
    let (id_b, code_b) = wait_req(&ev_b);
    assert_eq!(id_a, start.pairing_id);
    assert_eq!(code_a, code_b);

    ca.request(client_message::Kind::RespondPairing(
        RespondPairingRequest {
            pairing_id: id_a,
            accept: true,
        },
    ))
    .unwrap();
    cb.request(client_message::Kind::RespondPairing(
        RespondPairingRequest {
            pairing_id: id_b,
            accept: true,
        },
    ))
    .unwrap();

    let wait_conn = |ep: &IpcEndpoint| {
        let dl = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < dl, "timed out waiting for peer connected");
            let mut c = IpcClient::connect(ep).unwrap();
            let st = c.status().unwrap();
            if st.peers.iter().any(|p| p.connected) {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
    };
    wait_conn(a_ep);
    wait_conn(b_ep);
}

#[test]
fn module_waits_for_core_startup_refuses_duplicates_and_reconnects_after_restart() {
    let dir = TempDir::new("startup-reconnect");
    let cfg1 = daemon_cfg(&dir, "alice");
    let cfg2 = daemon_cfg(&dir, "alice");
    let ep = cfg1.ipc_endpoint.clone();

    // Launch module BEFORE core starts: must wait with capped backoff until core comes up.
    let ep_thread = ep.clone();
    let connect_handle = thread::spawn(move || {
        ModuleClient::connect(
            ModuleOptions::new("echo", 1)
                .with_endpoint(ep_thread)
                .with_reconnect_policy(fast_policy()),
        )
        .unwrap()
    });

    thread::sleep(Duration::from_millis(75));
    let mut daemon1 = spawn_daemon(cfg1);

    let mut client = connect_handle.join().unwrap();
    assert!(client.is_connected());

    // Initial connection event arrives cleanly.
    let ev = client.recv_event_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        ev,
        ModuleEvent::ConnectionState(ConnectionState::Connected { ref local_name, .. }) if local_name == "alice"
    ));

    // A second live registration for `"echo"` on the same core must fail with a typed error.
    let dup = ModuleClient::connect(
        ModuleOptions::new("echo", 1)
            .with_endpoint(ep.clone())
            .with_reconnect_policy(fast_policy()),
    );
    assert!(matches!(
        dup,
        Err(ModuleError::AlreadyRegistered { ref module, .. }) if module == "echo"
    ));

    // Restart core: SDK observes Disconnected, waits, re-registers, and surfaces Connected again.
    daemon1.shutdown();
    let dl_disc = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < dl_disc, "expected Disconnected event");
        if let Ok(ModuleEvent::ConnectionState(ConnectionState::Disconnected { .. })) =
            client.recv_event_timeout(Duration::from_millis(50))
        {
            break;
        }
    }

    thread::sleep(Duration::from_millis(60));
    let mut daemon2 = spawn_daemon(cfg2);
    let dl_reconn = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < dl_reconn,
            "expected Reconnected Connected event"
        );
        if let Ok(ModuleEvent::ConnectionState(ConnectionState::Connected {
            ref local_name, ..
        })) = client.recv_event_timeout(Duration::from_millis(50))
        {
            assert_eq!(local_name, "alice");
            break;
        }
    }
    assert!(client.is_connected());

    client.shutdown();
    daemon2.shutdown();
}

#[derive(Debug, Deserialize)]
struct EchoCfg {
    #[serde(default)]
    tag: String,
    max_bytes: i64,
}

fn echo_validator(sec: &ModuleConfigSection) -> Vec<ModuleValidationError> {
    if !sec.present {
        return Vec::new();
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    match sec.deserialize::<EchoCfg>() {
        Ok(Some(v)) => {
            if v.max_bytes <= 0 {
                vec![ModuleValidationError::new(
                    file,
                    "max_bytes",
                    "max_bytes must be positive",
                )]
            } else {
                Vec::new()
            }
        }
        Ok(None) => Vec::new(),
        Err(err) => vec![ModuleValidationError::new(file, "", err.to_string())],
    }
}

#[test]
fn module_config_merge_hot_reload_validation_unclaimed_and_save_preservation() {
    let dir = TempDir::new("config-sections");
    let base_path = dir.0.join("base.ctmt");
    let top_path = dir.0.join("top.ctmt");

    fs::write(
        &base_path,
        r#"
pointer: (speed: (win: 1.25))
echo: (
  tag: "from-base"
  max_bytes: 2048
)
"#,
    )
    .unwrap();
    fs::write(
        &top_path,
        r#"
echo: (
  max_bytes: 0
)
unclaimed-mod: (
  enabled: true
)
"#,
    )
    .unwrap();

    let merged =
        load_layered_user_config(std::slice::from_ref(&base_path), Some(&top_path)).unwrap();
    let mut cfg = daemon_cfg(&dir, "desktop");
    {
        let mut trust =
            omniput_net::TrustStore::load_or_create(cfg.trust_path.clone(), "desktop").unwrap();
        trust.upsert_peer(
            "win".to_string(),
            [0x22; 32],
            omniput_config::TrustScope::Direct,
            None,
            None,
        );
        trust.save_atomic().unwrap();
    }
    cfg.user_config = merged.config;
    cfg.user_config_provenance = merged.provenance;
    cfg.base_config_paths = vec![base_path.clone()];
    cfg.config_path = Some(top_path.clone());

    let mut daemon = spawn_daemon(cfg);
    let ep = daemon.ipc_endpoint().clone();

    let mut client = ModuleClient::connect(
        ModuleOptions::new("echo", 1)
            .with_endpoint(ep.clone())
            .with_reconnect_policy(fast_policy())
            .with_validator(echo_validator),
    )
    .unwrap();

    // Expect merged config (`tag` from base, `max_bytes: 0` from top) + 2 layers.
    let mut got_cfg = None;
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if let Ok(ModuleEvent::ConfigUpdated(sec)) =
            client.recv_event_timeout(Duration::from_millis(25))
        {
            got_cfg = Some(sec);
            break;
        }
    }
    let sec = got_cfg.expect("initial ConfigUpdated event");
    assert!(sec.present);
    assert_eq!(sec.layers.len(), 2);
    assert_eq!(sec.layers[0].source, ConfigLayerSource::Base);
    assert_eq!(sec.layers[1].source, ConfigLayerSource::Config);
    let decoded = sec.deserialize::<EchoCfg>().unwrap().unwrap();
    assert_eq!(decoded.tag, "from-base");
    assert_eq!(decoded.max_bytes, 0);

    // Wait briefly for validator's report_module_config_errors to reach ControlLoop, then query Status & CheckModuleConfigs.
    let mut ipc = IpcClient::connect(&ep).unwrap();
    let status_dl = Instant::now() + Duration::from_secs(3);
    let st = loop {
        let s = ipc.status().unwrap();
        if s.local_modules
            .first()
            .is_some_and(|m| !m.config_errors.is_empty())
        {
            break s;
        }
        assert!(
            Instant::now() < status_dl,
            "timed out waiting for validation error in status"
        );
        thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(st.local_modules[0].name, "echo");
    assert_eq!(st.local_modules[0].config_errors[0].key_path, "max_bytes");
    assert_eq!(
        st.config.as_ref().unwrap().unclaimed_modules,
        vec!["unclaimed-mod".to_string()]
    );

    // Verify interactive `check_module_configs` returns both validation errors and unclaimed warning.
    let check_sections: Vec<ProtoModuleSection> = {
        let re_merged =
            load_layered_user_config(std::slice::from_ref(&base_path), Some(&top_path)).unwrap();
        re_merged
            .config
            .modules
            .iter()
            .map(|(n, v)| ProtoModuleSection {
                module_name: n.clone(),
                present: true,
                merged_ctmt: render_module_section_value(n, v),
                layers: vec![ModuleConfigLayer {
                    source: ConfigValueSource::Config as i32,
                    file_path: top_path.display().to_string(),
                    ctmt: render_module_section_value(n, v),
                }],
            })
            .collect()
    };
    let check_resp = ipc.check_module_configs(check_sections).unwrap();
    assert_eq!(
        check_resp.unclaimed_sections,
        vec!["unclaimed-mod".to_string()]
    );
    assert_eq!(check_resp.reports.len(), 1);
    assert_eq!(check_resp.reports[0].module_name, "echo");
    assert_eq!(check_resp.reports[0].errors[0].key_path, "max_bytes");

    // Verify `--save` preserves module sections intact in `top.ctmt`.
    ipc.request(client_message::Kind::SetPointerSpeed(
        SetPointerSpeedRequest {
            target: "win".into(),
            reset: false,
            factor: 1.6,
            save: true,
        },
    ))
    .unwrap();
    let saved_txt = fs::read_to_string(&top_path).unwrap();
    assert!(saved_txt.contains("echo"), "{saved_txt}");
    assert!(saved_txt.contains("unclaimed-mod"), "{saved_txt}");

    // Hot-reload `top.ctmt` with a valid value and confirm module gets the new config & clears errors.
    let atomic_tmp = dir.0.join("top.ctmt.tmp");
    fs::write(
        &atomic_tmp,
        "pointer: (speed: (win: 1.6))\necho: (\n  max_bytes: 8192\n)\n",
    )
    .unwrap();
    fs::rename(&atomic_tmp, &top_path).unwrap();

    let reload_dl = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < reload_dl,
            "timed out waiting for hot-reloaded module config"
        );
        if let Ok(ModuleEvent::ConfigUpdated(next_sec)) =
            client.recv_event_timeout(Duration::from_millis(25))
            && let Ok(Some(parsed)) = next_sec.deserialize::<EchoCfg>()
            && parsed.max_bytes == 8192
        {
            assert_eq!(parsed.tag, "from-base");
            break;
        }
    }

    let clr_dl = Instant::now() + Duration::from_secs(3);
    loop {
        let s = ipc.status().unwrap();
        if s.local_modules[0].config_errors.is_empty()
            && s.config.as_ref().unwrap().unclaimed_modules.is_empty()
        {
            break;
        }
        assert!(
            Instant::now() < clr_dl,
            "errors/unclaimed did not clear after reload: {s:?}"
        );
        thread::sleep(Duration::from_millis(15));
    }

    client.shutdown();
    daemon.shutdown();
}

#[test]
fn module_messages_blobs_cancel_absent_refusal_presence_and_focus_events() {
    let dir = TempDir::new("msg-blob-focus");
    let cfg_a = daemon_cfg(&dir, "alice");
    let cfg_b = daemon_cfg(&dir, "bob");
    let mut daemon_a = spawn_daemon(cfg_a);
    let mut daemon_b = spawn_daemon(cfg_b);
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    let fp_a = daemon_a.local_fingerprint().to_hex();
    let fp_b = daemon_b.local_fingerprint().to_hex();

    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (_sub_w_a, mut sub_a) = IpcClient::connect(&ep_a)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();
    let (_sub_w_b, mut sub_b) = IpcClient::connect(&ep_b)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();

    let mut mod_a = ModuleClient::connect(
        ModuleOptions::new("echo", 2)
            .with_endpoint(ep_a.clone())
            .with_reconnect_policy(fast_policy()),
    )
    .unwrap();

    // Sending to `bob` while `echo` is not registered on `bob` must be refused with PeerModuleAbsent.
    assert!(matches!(
        mod_a.send_message(&fp_b, b"hello"),
        Err(ModuleError::PeerModuleAbsent { ref module, .. }) if module == "echo"
    ));
    assert!(matches!(
        mod_a.send_blob(&fp_b, b"blob"),
        Err(ModuleError::PeerModuleAbsent { ref module, .. }) if module == "echo"
    ));

    // Register `echo` on `bob` now.
    let mut mod_b = ModuleClient::connect(
        ModuleOptions::new("echo", 2)
            .with_endpoint(ep_b.clone())
            .with_reconnect_policy(fast_policy()),
    )
    .unwrap();

    // Wait for presence exchange and check `status` reports modules on each peer.
    let pres_dl = Instant::now() + Duration::from_secs(5);
    while mod_a.peers_with_module().is_empty() || mod_b.peers_with_module().is_empty() {
        assert!(Instant::now() < pres_dl, "timed out waiting for presence");
        let _ = mod_a.recv_event_timeout(Duration::from_millis(15));
        let _ = mod_b.recv_event_timeout(Duration::from_millis(15));
    }
    let st_a = IpcClient::connect(&ep_a).unwrap().status().unwrap();
    assert_eq!(st_a.local_modules[0].name, "echo");
    assert_eq!(st_a.peers[0].modules[0].name, "echo");
    assert_eq!(st_a.peers[0].modules[0].protocol_version, 2);

    // 1. Small reliable ordered messages.
    let msgs: [&[u8]; 5] = [b"m1", b"m2", b"m3", b"m4", b"m5"];
    for m in msgs {
        mod_a.send_message(&fp_b, m).unwrap();
    }
    let mut got_msgs = Vec::new();
    let msg_dl = Instant::now() + Duration::from_secs(5);
    while got_msgs.len() < msgs.len() {
        assert!(Instant::now() < msg_dl, "timed out waiting for messages");
        if let Ok(ModuleEvent::MessageReceived { payload, .. }) =
            mod_b.recv_event_timeout(Duration::from_millis(20))
        {
            got_msgs.push(payload);
        }
    }
    assert_eq!(
        got_msgs,
        msgs.iter().map(|m| m.to_vec()).collect::<Vec<_>>()
    );

    // 2. Multi-MiB blob transfer (`bob` -> `alice`) with completion verification.
    let blob_size = 3 * 1024 * 1024 + 321;
    let blob_data: Vec<u8> = (0..blob_size)
        .map(|i| ((i * 17) ^ (i >> 9)) as u8)
        .collect();
    let send_id = mod_b.send_blob(&fp_a, &blob_data).unwrap();
    let mut got_incoming = false;
    let mut got_progress = false;
    let mut got_received: Option<Vec<u8>> = None;
    let mut got_rx_done = false;
    let mut got_tx_done = false;
    let blob_dl = Instant::now() + Duration::from_secs(12);
    while !(got_incoming && got_received.is_some() && got_rx_done && got_tx_done) {
        assert!(Instant::now() < blob_dl, "timed out waiting for 3 MiB blob");
        if let Ok(ev) = mod_a.recv_event_timeout(Duration::from_millis(15)) {
            match ev {
                ModuleEvent::BlobIncoming { total_bytes, .. } => {
                    assert_eq!(total_bytes, blob_size as u64);
                    got_incoming = true;
                }
                ModuleEvent::BlobProgress { .. } => got_progress = true,
                ModuleEvent::BlobReceived { data, .. } => got_received = Some(data),
                ModuleEvent::BlobFinished { outcome, .. } => {
                    assert_eq!(outcome, BlobOutcome::Completed);
                    got_rx_done = true;
                }
                _ => {}
            }
        }
        if let Ok(ev) = mod_b.recv_event_timeout(Duration::from_millis(15)) {
            if let ModuleEvent::BlobFinished {
                transfer_id,
                outcome,
                ..
            } = ev
                && transfer_id == send_id
            {
                assert_eq!(outcome, BlobOutcome::Completed);
                got_tx_done = true;
            } else if let ModuleEvent::BlobProgress { .. } = ev {
                got_progress = true;
            }
        }
    }
    assert!(got_progress);
    assert_eq!(got_received.unwrap(), blob_data);

    // 3. Cancellation from sender side after offer is accepted on receiver.
    let cancel_payload = vec![0xAB; 4 * 1024 * 1024];
    let c_id = mod_a.send_blob(&fp_b, &cancel_payload).unwrap();
    let offer_dl = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < offer_dl,
            "timed out waiting for receiver offer"
        );
        if let Ok(ModuleEvent::BlobIncoming { .. }) =
            mod_b.recv_event_timeout(Duration::from_millis(15))
        {
            break;
        }
    }
    mod_a.cancel_blob(c_id, "sender abort").unwrap();
    let mut sender_cancelled = false;
    let mut recv_cancelled = false;
    let c_dl = Instant::now() + Duration::from_secs(5);
    while !(sender_cancelled && recv_cancelled) {
        assert!(
            Instant::now() < c_dl,
            "timed out waiting for cancel propagation"
        );
        if let Ok(ModuleEvent::BlobFinished {
            transfer_id,
            outcome,
            ..
        }) = mod_a.recv_event_timeout(Duration::from_millis(15))
            && transfer_id == c_id
        {
            assert_eq!(outcome, BlobOutcome::CancelledLocal);
            sender_cancelled = true;
        }
        if let Ok(ModuleEvent::BlobFinished { outcome, .. }) =
            mod_b.recv_event_timeout(Duration::from_millis(15))
            && outcome == BlobOutcome::CancelledByPeer
        {
            recv_cancelled = true;
        }
    }

    // 4. Receiver-side cancellation.
    let r_id = mod_a.send_blob(&fp_b, &cancel_payload).unwrap();
    let mut b_in_id = None;
    let r_dl = Instant::now() + Duration::from_secs(5);
    while b_in_id.is_none() {
        assert!(Instant::now() < r_dl, "timed out waiting for inbound offer");
        if let Ok(ModuleEvent::BlobIncoming { transfer_id, .. }) =
            mod_b.recv_event_timeout(Duration::from_millis(15))
        {
            b_in_id = Some(transfer_id);
        }
    }
    mod_b
        .cancel_blob(b_in_id.unwrap(), "receiver abort")
        .unwrap();
    let mut s_peer_cancelled = false;
    let mut r_local_cancelled = false;
    let rc_dl = Instant::now() + Duration::from_secs(5);
    while !(s_peer_cancelled && r_local_cancelled) {
        assert!(
            Instant::now() < rc_dl,
            "timed out waiting for receiver abort"
        );
        if let Ok(ModuleEvent::BlobFinished {
            transfer_id,
            outcome,
            ..
        }) = mod_a.recv_event_timeout(Duration::from_millis(15))
            && transfer_id == r_id
        {
            assert_eq!(outcome, BlobOutcome::CancelledByPeer);
            s_peer_cancelled = true;
        }
        if let Ok(ModuleEvent::BlobFinished {
            transfer_id,
            outcome,
            ..
        }) = mod_b.recv_event_timeout(Duration::from_millis(15))
            && transfer_id == b_in_id.unwrap()
        {
            assert_eq!(outcome, BlobOutcome::CancelledLocal);
            r_local_cancelled = true;
        }
    }

    // 5. Enriched FocusChanged events on both IPC subscribers and modules.
    let mut ipc_a = IpcClient::connect(&ep_a).unwrap();
    ipc_a
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();

    // External IPC subscriber on alice sees Local (`alice`) -> Remote (`bob`), reason CliOrIpc.
    let sub_ev_a = wait_ipc_focus(&mut sub_a, Duration::from_secs(5));
    assert_eq!(sub_ev_a.from.as_ref().unwrap().name, "alice");
    assert!(sub_ev_a.from.as_ref().unwrap().is_local);
    assert_eq!(sub_ev_a.to.as_ref().unwrap().name, "bob");
    assert!(!sub_ev_a.to.as_ref().unwrap().is_local);
    assert_eq!(sub_ev_a.reason, FocusChangeReason::CliOrIpc as i32);

    // Module on alice sees the same rich FocusChanged event.
    let mod_fc_a = wait_module_focus(&mod_a, Duration::from_secs(5));
    assert_eq!(mod_fc_a.0, "alice");
    assert_eq!(mod_fc_a.1, "bob");
    assert_eq!(mod_fc_a.2, SdkFocusReason::CliOrIpc);

    // External IPC subscriber and module on bob see `alice` -> `bob` (is_local=true), reason RemoteEnter.
    let sub_ev_b = wait_ipc_focus(&mut sub_b, Duration::from_secs(5));
    assert_eq!(sub_ev_b.from.as_ref().unwrap().name, "alice");
    assert_eq!(sub_ev_b.to.as_ref().unwrap().name, "bob");
    assert!(sub_ev_b.to.as_ref().unwrap().is_local);
    assert_eq!(sub_ev_b.reason, FocusChangeReason::RemoteEnter as i32);

    // Return home: GoHome -> alice sees `bob` -> `alice`, bob sees `bob` -> `alice` (RemoteLeave).
    ipc_a
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();
    let sub_home_a = wait_ipc_focus(&mut sub_a, Duration::from_secs(5));
    assert_eq!(sub_home_a.from.as_ref().unwrap().name, "bob");
    assert_eq!(sub_home_a.to.as_ref().unwrap().name, "alice");
    assert_eq!(sub_home_a.reason, FocusChangeReason::CliOrIpc as i32);

    let sub_home_b = wait_ipc_focus(&mut sub_b, Duration::from_secs(5));
    assert_eq!(sub_home_b.from.as_ref().unwrap().name, "bob");
    assert_eq!(sub_home_b.to.as_ref().unwrap().name, "alice");
    assert_eq!(sub_home_b.reason, FocusChangeReason::RemoteLeave as i32);

    mod_a.shutdown();
    mod_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

fn wait_ipc_focus(
    sub: &mut IpcEventReceiver,
    timeout: Duration,
) -> omniput_proto::ipc_wire::ipc::FocusChangedEvent {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if let Ok(Some(ev)) = sub.recv_timeout(Duration::from_millis(25))
            && let Some(ipc_event::Kind::FocusChanged(fc)) = ev.kind
        {
            return fc;
        }
    }
    panic!("timed out waiting for FocusChangedEvent");
}

fn wait_module_focus(client: &ModuleClient, timeout: Duration) -> (String, String, SdkFocusReason) {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if let Ok(ModuleEvent::FocusChanged {
            from, to, reason, ..
        }) = client.recv_event_timeout(Duration::from_millis(25))
        {
            return (from.name, to.name, reason);
        }
    }
    panic!("timed out waiting for ModuleEvent::FocusChanged");
}
