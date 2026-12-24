//! End-to-end tests for `omniput-clipboard-core` across paired in-process
//! `omniput-core` daemons and [`FakeClipboardBackend`].

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageBuffer, ImageFormat, ImageReader, Rgba};
use omniput_backend::{
    BackendError, CaptureBackend, CaptureSession, ControlledState, Edge, EdgeGate, EdgeHit,
    EdgeMonitor, EmitBackend, ErrorClass, GrabGuard, GrabRelease, IdleEvent, ReleaseCursorHint,
    StaticPointerEnvironmentReader,
};
use omniput_clipboard_core::{
    ClipboardFormat, ClipboardRunner, FakeClipboardBackend, FakeClipboardHandle,
    FakeClipboardOwner, FetchFailure, LocalClipboardData, LogSink, clipboard_module_options,
};
use omniput_config::load_layered_user_config;
use omniput_core::{CoreDaemon, DaemonConfig};
use omniput_ipc::{IpcClient, IpcEndpoint, IpcEventReceiver};
use omniput_module_sdk::ReconnectPolicy;
use omniput_net::{NetConfig, TimingConfig};
use omniput_proto::Event;
use omniput_proto::ipc_wire::ipc::{
    AcceptPairingRequest, GoHomeRequest, GoPeerRequest, ModuleNoticeEvent, RespondPairingRequest,
    StartPairingRequest, client_message, daemon_response, ipc_event,
};
use thiserror::Error;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let s = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("omniput-clip-e2e-{tag}-{}-{s}", std::process::id()));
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
            r"\\.\pipe\omniput-clipe2e-{name}-{}-{}",
            std::process::id(),
            dir.0.file_name().unwrap().to_string_lossy()
        ))
    }
}

fn daemon_cfg(dir: &TempDir, name: &str, config_ctmt: Option<&str>) -> DaemonConfig {
    let mut net = NetConfig::loopback(name);
    net.timing = fast_timing();
    let cfg_path = dir.0.join(format!("{name}.config.ctmt"));
    let (user_config, user_config_provenance) = if let Some(raw) = config_ctmt {
        fs::write(&cfg_path, raw).unwrap();
        let loaded = load_layered_user_config(&[], Some(&cfg_path)).unwrap();
        (loaded.config, loaded.provenance)
    } else {
        Default::default()
    };
    DaemonConfig {
        device_name: name.to_string(),
        name_overridden: false,
        listen_overridden: false,
        net,
        user_config,
        user_config_provenance,
        base_config_paths: Vec::new(),
        config_path: Some(cfg_path),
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

fn fast_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(15),
        max_delay: Duration::from_millis(60),
    }
}

fn make_capture_logger() -> (LogSink, Arc<Mutex<Vec<String>>>) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let lines_cl = Arc::clone(&lines);
    let sink: LogSink = Arc::new(move |line: &str| {
        lines_cl.lock().unwrap().push(line.to_string());
    });
    (sink, lines)
}

fn start_clipboard(
    ep: &IpcEndpoint,
    fetch_timeout: Duration,
) -> (
    ClipboardRunner,
    FakeClipboardHandle,
    Arc<Mutex<Vec<String>>>,
) {
    let (backend, handle, events_rx) = FakeClipboardBackend::new();
    let (logger, logs) = make_capture_logger();
    let opts = clipboard_module_options()
        .with_endpoint(ep.clone())
        .with_reconnect_policy(fast_policy());
    let runner = ClipboardRunner::start(opts, backend, events_rx, logger, fetch_timeout).unwrap();
    (runner, handle, logs)
}

fn wait_until(timeout: Duration, msg: &str, mut cond: impl FnMut() -> bool) {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out: {msg}");
}

fn wait_for_module_notice(
    rx: &IpcEventReceiver,
    timeout: Duration,
    kind: &str,
) -> ModuleNoticeEvent {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if let Ok(Some(ev)) = rx.recv_timeout(Duration::from_millis(25))
            && let Some(ipc_event::Kind::ModuleNotice(n)) = ev.kind
            && n.event_kind == kind
        {
            return n;
        }
    }
    panic!("timed out waiting for ModuleNoticeEvent `{kind}`");
}

#[test]
fn offer_on_focus_leave_only_when_changed_inline_small_and_no_echo() {
    let dir = TempDir::new("basic-sync");
    let mut daemon_a = spawn_daemon(daemon_cfg(&dir, "alice", None));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();

    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (mut clip_a, fake_a, logs_a) = start_clipboard(&ep_a, Duration::from_secs(5));
    let (mut clip_b, fake_b, logs_b) = start_clipboard(&ep_b, Duration::from_secs(5));

    wait_until(Duration::from_secs(5), "peer clipboard presence", || {
        !clip_a.handle().peers_with_module().is_empty()
            && !clip_b.handle().peers_with_module().is_empty()
    });

    // Local copy on alice must NOT send an offer while focus stays on alice.
    fake_a.set_local_text("hello-inline-world");
    thread::sleep(Duration::from_millis(80));
    assert_eq!(fake_b.set_remote_calls(), 0);

    // Move focus alice -> bob: alice sends Offer with inline text.
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();

    wait_until(Duration::from_secs(5), "bob receives inline offer", || {
        fake_b.set_remote_calls() == 1
    });
    assert_eq!(
        fake_b
            .paste(ClipboardFormat::Text, Duration::from_secs(1))
            .unwrap(),
        b"hello-inline-world"
    );
    assert_eq!(fake_b.owner(), FakeClipboardOwner::Module);

    // Return home without copying on bob: bob must NOT echo alice's content back.
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(fake_a.set_remote_calls(), 0);

    // Move alice -> bob again without changing alice's clipboard: no duplicate offer!
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(fake_b.set_remote_calls(), 1);

    // Reverse direction: bob copies HTML + text locally, then focus returns to alice.
    let mut bob_formats = BTreeMap::new();
    bob_formats.insert(ClipboardFormat::Text, b"bob-text-secret-free".to_vec());
    bob_formats.insert(ClipboardFormat::Html, b"<b>bob</b>".to_vec());
    fake_b.set_local_data(LocalClipboardData {
        formats: bob_formats,
        secret: false,
    });
    thread::sleep(Duration::from_millis(60));
    assert_eq!(fake_a.set_remote_calls(), 0);

    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();

    wait_until(Duration::from_secs(5), "alice receives bob offer", || {
        fake_a.set_remote_calls() == 1
    });
    assert_eq!(
        fake_a
            .paste(ClipboardFormat::Text, Duration::from_secs(1))
            .unwrap(),
        b"bob-text-secret-free"
    );
    assert_eq!(
        fake_a
            .paste(ClipboardFormat::Html, Duration::from_secs(1))
            .unwrap(),
        b"<b>bob</b>"
    );

    // Contents must never appear in logs.
    for line in logs_a
        .lock()
        .unwrap()
        .iter()
        .chain(logs_b.lock().unwrap().iter())
    {
        assert!(!line.contains("hello-inline-world"), "leaked text: {line}");
        assert!(
            !line.contains("bob-text-secret-free"),
            "leaked text: {line}"
        );
        assert!(!line.contains("<b>bob</b>"), "leaked html: {line}");
    }

    let _ = clip_a.shutdown();
    let _ = clip_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn lazy_fetch_large_image_with_png_normalization() {
    let dir = TempDir::new("lazy-png");
    let mut daemon_a = spawn_daemon(daemon_cfg(
        &dir,
        "alice",
        Some("clipboard: (\n  inline_max_bytes: 512\n)\n"),
    ));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (mut clip_a, fake_a, _) = start_clipboard(&ep_a, Duration::from_secs(5));
    let (mut clip_b, fake_b, _) = start_clipboard(&ep_b, Duration::from_secs(5));

    wait_until(Duration::from_secs(5), "peer clipboard presence", || {
        !clip_a.handle().peers_with_module().is_empty()
            && !clip_b.handle().peers_with_module().is_empty()
    });

    // Generate a 120x120 non-uniform BMP image (> 512 B even after PNG compression).
    let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(120, 120, |x, y| {
        Rgba([
            ((x * 7 + y * 3) % 256) as u8,
            (((x * 13) ^ (y * 11)) % 256) as u8,
            ((x + y * 19) % 256) as u8,
            255,
        ])
    }));
    let mut bmp_bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bmp_bytes), ImageFormat::Bmp)
        .unwrap();

    fake_a.set_local_raw_image(bmp_bytes, Some("image/bmp"), false);
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();

    wait_until(
        Duration::from_secs(5),
        "bob receives lazy image offer",
        || fake_b.set_remote_calls() == 1,
    );

    // Verify image was NOT inlined (inline_max_bytes = 512) and was advertised as ImagePng.
    let offer = fake_b.current_remote_offer().unwrap();
    assert_eq!(offer.formats.len(), 1);
    assert_eq!(offer.formats[0].0, ClipboardFormat::ImagePng);
    assert!(offer.formats[0].1 > 512);
    assert!(offer.inline_payloads.is_empty());

    // Pasting lazily fetches via blob and returns valid normalized PNG matching 120x120.
    let png_bytes = fake_b
        .paste(ClipboardFormat::ImagePng, Duration::from_secs(10))
        .unwrap();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let decoded = ImageReader::with_format(Cursor::new(&png_bytes), ImageFormat::Png)
        .decode()
        .unwrap();
    assert_eq!(decoded.width(), 120);
    assert_eq!(decoded.height(), 120);

    let _ = clip_a.shutdown();
    let _ = clip_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn too_large_refused_with_log_and_ipc_event() {
    let dir = TempDir::new("too-large");
    let mut daemon_a = spawn_daemon(daemon_cfg(
        &dir,
        "alice",
        Some("clipboard: (\n  max_bytes: 1024\n  inline_max_bytes: 512\n)\n"),
    ));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (_sub_w, sub_a) = IpcClient::connect(&ep_a)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();

    let (mut clip_a, fake_a, logs_a) = start_clipboard(&ep_a, Duration::from_secs(5));
    let (mut clip_b, fake_b, _) = start_clipboard(&ep_b, Duration::from_secs(5));

    wait_until(Duration::from_secs(5), "peer clipboard presence", || {
        !clip_a.handle().peers_with_module().is_empty()
            && !clip_b.handle().peers_with_module().is_empty()
    });

    let huge_text = "SENSITIVE_TOO_LARGE_TOKEN_".repeat(100);
    fake_a.set_local_text(&huge_text);

    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();

    let notice = wait_for_module_notice(&sub_a, Duration::from_secs(5), "too_large");
    assert_eq!(notice.module_name, "clipboard");
    assert!(!notice.reason.contains("SENSITIVE_TOO_LARGE_TOKEN"));
    assert_eq!(fake_b.set_remote_calls(), 0);

    let logs = logs_a.lock().unwrap();
    assert!(logs.iter().any(|l| l.contains("too large")));
    for l in logs.iter() {
        assert!(!l.contains("SENSITIVE_TOO_LARGE_TOKEN"));
    }
    drop(logs);

    let _ = clip_a.shutdown();
    let _ = clip_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn secret_carried_cleared_on_source_clear_and_send_secrets_false() {
    let dir = TempDir::new("secrets");
    let mut daemon_a = spawn_daemon(daemon_cfg(&dir, "alice", None));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (mut clip_a, fake_a, logs_a) = start_clipboard(&ep_a, Duration::from_secs(5));
    let (mut clip_b, fake_b, logs_b) = start_clipboard(&ep_b, Duration::from_secs(5));

    wait_until(Duration::from_secs(5), "peer clipboard presence", || {
        !clip_a.handle().peers_with_module().is_empty()
            && !clip_b.handle().peers_with_module().is_empty()
    });

    // 1. Secret offered -> receiver marks secret -> source clear -> receiver clears.
    fake_a.set_local_secret_text("pw-hunter2");
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    wait_until(Duration::from_secs(5), "bob receives secret", || {
        fake_b.set_remote_calls() == 1
    });
    assert!(fake_b.is_secret());
    assert_eq!(
        fake_b
            .paste(ClipboardFormat::Text, Duration::from_secs(1))
            .unwrap(),
        b"pw-hunter2"
    );

    fake_a.clear_local();
    wait_until(Duration::from_secs(5), "bob clears secret offer", || {
        fake_b.clear_remote_calls() == 1
    });
    assert!(fake_b.current_remote_offer().is_none());
    assert!(!fake_b.is_secret());

    // 2. Receiver copied local content -> source clearing old secret must NOT clear receiver's copy.
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();
    fake_a.set_local_secret_text("pw-second");
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    wait_until(Duration::from_secs(5), "bob receives second secret", || {
        fake_b.set_remote_calls() == 2
    });
    fake_b.set_local_text("bob-own-work");
    fake_a.clear_local();
    thread::sleep(Duration::from_millis(120));
    assert_eq!(fake_b.clear_remote_calls(), 1);
    assert_eq!(
        fake_b
            .paste(ClipboardFormat::Text, Duration::from_secs(1))
            .unwrap(),
        b"bob-own-work"
    );

    // 3. Hot reload `send_secrets: false` prevents offering secrets.
    let cfg_path_a = dir.0.join("alice.config.ctmt");
    let tmp_cfg = dir.0.join("alice.config.tmp");
    fs::write(&tmp_cfg, "clipboard: (\n  send_secrets: false\n)\n").unwrap();
    fs::rename(&tmp_cfg, &cfg_path_a).unwrap();

    wait_until(
        Duration::from_secs(5),
        "alice applies send_secrets=false",
        || {
            logs_a
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("send_secrets=false"))
        },
    );

    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();
    fake_a.set_local_secret_text("pw-must-not-leave");
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    thread::sleep(Duration::from_millis(120));
    assert_eq!(fake_b.set_remote_calls(), 2);

    // Never log secrets.
    for line in logs_a
        .lock()
        .unwrap()
        .iter()
        .chain(logs_b.lock().unwrap().iter())
    {
        assert!(!line.contains("pw-hunter2"));
        assert!(!line.contains("pw-second"));
        assert!(!line.contains("pw-must-not-leave"));
    }

    let _ = clip_a.shutdown();
    let _ = clip_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn peer_without_module_and_stale_fetch_emit_notice() {
    let dir = TempDir::new("absent-and-stale");
    let mut daemon_a = spawn_daemon(daemon_cfg(
        &dir,
        "alice",
        Some("clipboard: (\n  inline_max_bytes: 0\n)\n"),
    ));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (mut clip_a, fake_a, _) = start_clipboard(&ep_a, Duration::from_secs(5));

    // Focus moves while bob has NO clipboard module: alice must not crash or fail.
    fake_a.set_local_text("before-bob-joined");
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();

    // Now start clipboard on bob and subscribe to bob's IPC events.
    let (_sub_w, sub_b) = IpcClient::connect(&ep_b)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();
    let (mut clip_b, fake_b, _) = start_clipboard(&ep_b, Duration::from_secs(5));
    wait_until(Duration::from_secs(5), "peer clipboard presence", || {
        !clip_a.handle().peers_with_module().is_empty()
            && !clip_b.handle().peers_with_module().is_empty()
    });

    // Offer with inline_max_bytes = 0 so text is fetched lazily.
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    wait_until(Duration::from_secs(5), "bob gets lazy offer seq 1", || {
        fake_b.set_remote_calls() == 1
    });

    // Replace alice's local selection before bob fetches -> fetch for seq 1 is stale!
    fake_a.set_local_text("newer-local-text");
    thread::sleep(Duration::from_millis(60));

    let err = fake_b
        .paste(ClipboardFormat::Text, Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(err, FetchFailure::StaleSeq);
    let notice = wait_for_module_notice(&sub_b, Duration::from_secs(5), "fetch_failed");
    assert_eq!(notice.module_name, "clipboard");
    assert!(
        notice.reason.contains("stale"),
        "unexpected reason: {}",
        notice.reason
    );

    let _ = clip_a.shutdown();
    let _ = clip_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}

#[test]
fn config_validation_hot_reload_disabled_and_core_restart() {
    let dir = TempDir::new("config-restart");
    let cfg_path_a = dir.0.join("alice.config.ctmt");

    // Start with invalid clipboard config (inline_max_bytes > max_bytes).
    let mut daemon_a1 = spawn_daemon(daemon_cfg(
        &dir,
        "alice",
        Some("clipboard: (\n  max_bytes: 1024\n  inline_max_bytes: 2048\n)\n"),
    ));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a1.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (mut clip_a, fake_a, logs_a) = start_clipboard(&ep_a, Duration::from_secs(5));
    let (mut clip_b, fake_b, _) = start_clipboard(&ep_b, Duration::from_secs(5));

    // Verify status reports validation error on `clipboard`.
    wait_until(
        Duration::from_secs(5),
        "status shows clipboard validation error",
        || {
            let st = IpcClient::connect(&ep_a).unwrap().status().unwrap();
            st.local_modules
                .iter()
                .any(|m| m.name == "clipboard" && !m.config_errors.is_empty())
        },
    );

    // Hot-reload to `enabled: false`: clears validation error, stays registered, stops offering.
    let tmp = dir.0.join("alice.config.tmp");
    fs::write(&tmp, "clipboard: (\n  enabled: false\n)\n").unwrap();
    fs::rename(&tmp, &cfg_path_a).unwrap();

    wait_until(
        Duration::from_secs(5),
        "validation error cleared and disabled applied",
        || {
            let st = IpcClient::connect(&ep_a).unwrap().status().unwrap();
            let err_cleared = st
                .local_modules
                .iter()
                .any(|m| m.name == "clipboard" && m.config_errors.is_empty());
            let logged = logs_a
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("enabled=false"));
            err_cleared && logged
        },
    );

    fake_a.set_local_text("should-not-send-when-disabled");
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(fake_b.set_remote_calls(), 0);

    // Hot-reload back to `enabled: true`.
    fs::write(
        &tmp,
        "clipboard: (\n  enabled: true\n  max_bytes: 1048576\n)\n",
    )
    .unwrap();
    fs::rename(&tmp, &cfg_path_a).unwrap();
    wait_until(Duration::from_secs(5), "re-enabled config applied", || {
        logs_a
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("enabled=true, max_bytes=1048576"))
    });

    // Restart core daemon on alice while `clip_a` stays running.
    daemon_a1.shutdown();
    thread::sleep(Duration::from_millis(80));
    let mut daemon_a2 = spawn_daemon(daemon_cfg(
        &dir,
        "alice",
        Some("clipboard: (\n  enabled: true\n  max_bytes: 1048576\n)\n"),
    ));

    let dl = Instant::now() + Duration::from_secs(8);
    let mut last_st = None;
    loop {
        if let Ok(mut c) = IpcClient::connect(&ep_a)
            && let Ok(st) = c.status()
        {
            let ready = st.local_modules.iter().any(|m| m.name == "clipboard")
                && st
                    .peers
                    .iter()
                    .any(|p| p.connected && p.modules.iter().any(|m| m.name == "clipboard"));
            if ready {
                break;
            }
            last_st = Some(st);
        }
        assert!(
            Instant::now() < dl,
            "timed out waiting for clipboard reconnect after core restart; last status: {last_st:?}; logs: {:?}",
            logs_a.lock().unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Sync works after core restart!
    fake_a.set_local_text("after-core-restart");
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    wait_until(
        Duration::from_secs(5),
        "bob receives offer after core restart",
        || fake_b.set_remote_calls() == 1,
    );
    assert_eq!(
        fake_b
            .paste(ClipboardFormat::Text, Duration::from_secs(1))
            .unwrap(),
        b"after-core-restart"
    );

    let _ = clip_a.shutdown();
    let _ = clip_b.shutdown();
    daemon_a2.shutdown();
    daemon_b.shutdown();
}

#[test]
fn inline_payload_over_4k_uses_blob_and_offline_fetch_emits_notice() {
    let dir = TempDir::new("inline-blob-and-offline");
    let mut daemon_a = spawn_daemon(daemon_cfg(&dir, "alice", None));
    let mut daemon_b = spawn_daemon(daemon_cfg(&dir, "bob", None));
    let ep_a = daemon_a.ipc_endpoint().clone();
    let ep_b = daemon_b.ipc_endpoint().clone();
    pair_daemons(&ep_a, &ep_b, daemon_b.local_addr());

    let (_sub_w, sub_b) = IpcClient::connect(&ep_b)
        .unwrap()
        .subscribe()
        .unwrap()
        .split();
    let (mut clip_a, fake_a, _) = start_clipboard(&ep_a, Duration::from_secs(5));
    let (mut clip_b, fake_b, _) = start_clipboard(&ep_b, Duration::from_secs(5));

    wait_until(Duration::from_secs(5), "peer clipboard presence", || {
        !clip_a.handle().peers_with_module().is_empty()
            && !clip_b.handle().peers_with_module().is_empty()
    });

    // 10 KiB text (> 4 KiB small-message limit, <= 64 KiB inline_max_bytes default).
    let medium_text = "0123456789abcdef".repeat(640);
    assert_eq!(medium_text.len(), 10_240);
    fake_a.set_local_text(&medium_text);

    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    wait_until(
        Duration::from_secs(5),
        "bob receives 10 KiB inline offer",
        || fake_b.set_remote_calls() == 1,
    );
    assert!(
        fake_b
            .current_remote_offer()
            .unwrap()
            .inline_payloads
            .contains_key(&ClipboardFormat::Text)
    );
    assert_eq!(
        fake_b
            .paste(ClipboardFormat::Text, Duration::from_secs(1))
            .unwrap(),
        medium_text.as_bytes()
    );

    // Now test lazy image fetch failing when source clipboard module disconnects.
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoHome(GoHomeRequest {}))
        .unwrap();
    let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(260, 260, |x, y| {
        Rgba([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8, 255])
    }));
    let mut png_bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .unwrap();
    assert!(png_bytes.len() > 65_536);

    let mut fmts = BTreeMap::new();
    fmts.insert(ClipboardFormat::ImagePng, png_bytes);
    fake_a.set_local_data(LocalClipboardData {
        formats: fmts,
        secret: false,
    });
    IpcClient::connect(&ep_a)
        .unwrap()
        .request(client_message::Kind::GoPeer(GoPeerRequest {
            target: "bob".into(),
        }))
        .unwrap();
    wait_until(
        Duration::from_secs(5),
        "bob receives lazy png offer",
        || fake_b.set_remote_calls() == 2,
    );

    // Shut down alice's clipboard module before bob pastes -> PeerModuleAbsent + IPC notice.
    let _ = clip_a.shutdown();
    wait_until(
        Duration::from_secs(5),
        "bob sees alice clipboard absent",
        || clip_b.handle().peers_with_module().is_empty(),
    );

    let err = fake_b
        .paste(ClipboardFormat::ImagePng, Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(err, FetchFailure::PeerModuleAbsent);
    let notice = wait_for_module_notice(&sub_b, Duration::from_secs(5), "fetch_failed");
    assert_eq!(notice.module_name, "clipboard");

    let _ = clip_b.shutdown();
    daemon_a.shutdown();
    daemon_b.shutdown();
}
