//! Linux Wayland clipboard backend using `ext-data-control-v1` (preferred) or
//! `zwlr-data-control-unstable-v1` (fallback).
//!
//! Runs a dedicated synchronous Wayland `EventQueue` thread with non-blocking
//! `send` fulfillment on bounded worker threads, ignores PRIMARY selection,
//! suppresses self-selection echoes via a per-instance owner MIME and clear
//! sync barriers, and exits with a fatal backend event if the compositor goes
//! away.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_clipboard_core::{
    BackendEvent, ClipboardBackend, ClipboardFormat, DEFAULT_FETCH_TIMEOUT,
    LINUX_HTML_READ_PRIORITY, LINUX_TEXT_MIME_ALIASES, LINUX_TEXT_READ_PRIORITY,
    LocalClipboardData, LogSink, MIME_HTML, MIME_IMAGE_PNG, MIME_SECRET_HINT, OutboundOsOffer,
    ReadSelectionError, SECRET_HINT_VALUE, image_format_from_mime, is_secret_hint_value,
    normalize_html, normalize_image_to_png, normalize_text, validate_png_bytes,
};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::OFlags;
use rustix::pipe::PipeFlags;
use thiserror::Error;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_callback, wl_display, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};

const MAX_CONCURRENT_WORKERS: usize = 16;
const READ_PIPE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_PIPE_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_FETCH_WAIT: Duration =
    Duration::from_millis(DEFAULT_FETCH_TIMEOUT.as_millis() as u64 + 2_000);

#[derive(Debug, Error)]
pub enum WaylandClipboardError {
    #[error("failed to connect to Wayland display: {0}")]
    Connect(String),
    #[error("Wayland protocol/dispatch error: {0}")]
    Protocol(String),
    #[error("compositor offers neither ext-data-control-v1 nor zwlr-data-control-unstable-v1")]
    NoDataControlProtocol,
    #[error("Wayland compositor advertised no wl_seat")]
    NoSeat,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Verifies `WAYLAND_DISPLAY` (and `XDG_RUNTIME_DIR` for relative display names)
/// up front so missing session environment fails immediately.
pub fn validate_wayland_env() -> Result<(), String> {
    validate_wayland_env_with(|k| std::env::var_os(k))
}

fn validate_wayland_env_with<F>(get_env: F) -> Result<(), String>
where
    F: Fn(&str) -> Option<OsString>,
{
    let display = get_env("WAYLAND_DISPLAY")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            "WAYLAND_DISPLAY is not set; omniput-clipboard requires an active Wayland session"
                .to_string()
        })?;
    let display_str = display.to_string_lossy();
    if !display_str.starts_with('/') && !get_env("XDG_RUNTIME_DIR").is_some_and(|v| !v.is_empty()) {
        return Err(format!(
            "XDG_RUNTIME_DIR is not set (required to locate Wayland display socket `{display_str}`)"
        ));
    }
    Ok(())
}

enum BackendCmd {
    ReadLocalSelection {
        max_bytes: u64,
        reply: mpsc::Sender<Result<Option<LocalClipboardData>, ReadSelectionError>>,
    },
    SetRemoteOffer {
        offer: OutboundOsOffer,
        reply: mpsc::Sender<Result<(), String>>,
    },
    ClearRemoteOffer {
        reply: mpsc::Sender<Result<(), String>>,
    },
    Shutdown,
}

/// Synchronous handle implementing [`ClipboardBackend`] backed by a dedicated
/// Wayland event-queue thread.
pub struct WaylandClipboardBackend {
    cmd_tx: mpsc::Sender<BackendCmd>,
    wake_write_fd: OwnedFd,
    worker_thread: Option<JoinHandle<()>>,
}

impl WaylandClipboardBackend {
    /// Connects to the Wayland compositor, selects `ext-data-control-v1` (or
    /// `zwlr-data-control-unstable-v1` fallback), and spawns the Wayland loop thread.
    pub fn connect(
        logger: LogSink,
    ) -> Result<(Self, mpsc::Receiver<BackendEvent>), WaylandClipboardError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| WaylandClipboardError::Connect(e.to_string()))?;
        let display = conn.display();
        let mut queue: EventQueue<WaylandState> = conn.new_event_queue();
        let qh = queue.handle();

        let (events_tx, events_rx) = mpsc::channel();
        let (wake_read_fd, wake_write_fd) = create_nonblocking_pipe()?;
        let owner_mime = format!(
            "application/x-omniput-owner-{:08x}-{:08x}",
            std::process::id(),
            0x9e37_79b9u32
        );

        let mut state = WaylandState::new(owner_mime, events_tx.clone(), Arc::clone(&logger));
        let _registry = display.get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .map_err(|e| WaylandClipboardError::Protocol(e.to_string()))?;

        let Some(seat) = state.seat.clone() else {
            return Err(WaylandClipboardError::NoSeat);
        };

        if let Some(ext_mgr) = state.ext_manager.clone() {
            let dev = ext_mgr.get_data_device(&seat, &qh, ());
            state.backend_proto = Some(ActiveProtocol::Ext {
                manager: ext_mgr,
                device: dev,
            });
            logger("clipboard: using Wayland ext-data-control-v1");
        } else if let Some(wlr_mgr) = state.wlr_manager.clone() {
            let dev = wlr_mgr.get_data_device(&seat, &qh, ());
            state.backend_proto = Some(ActiveProtocol::Wlr {
                manager: wlr_mgr,
                device: dev,
            });
            logger("clipboard: using Wayland zwlr-data-control-unstable-v1 (fallback)");
        } else {
            return Err(WaylandClipboardError::NoDataControlProtocol);
        }

        // Pull initial selection offer without treating startup state as a fatal issue.
        queue
            .roundtrip(&mut state)
            .map_err(|e| WaylandClipboardError::Protocol(e.to_string()))?;
        state.initial_roundtrip_done = true;

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let worker_thread = thread::Builder::new()
            .name("omniput-wayland-clipboard".to_string())
            .spawn(move || {
                if let Err(err) =
                    run_wayland_thread(conn, display, queue, qh, state, cmd_rx, wake_read_fd)
                {
                    let _ = events_tx.send(BackendEvent::FatalError(err));
                }
            })
            .map_err(WaylandClipboardError::Io)?;

        Ok((
            Self {
                cmd_tx,
                wake_write_fd,
                worker_thread: Some(worker_thread),
            },
            events_rx,
        ))
    }

    fn send_cmd(&self, cmd: BackendCmd) -> Result<(), String> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| "Wayland clipboard thread is not running".to_string())?;
        let _ = rustix::io::write(&self.wake_write_fd, &[1u8]);
        Ok(())
    }
}

impl ClipboardBackend for WaylandClipboardBackend {
    fn read_local_selection(
        &mut self,
        max_bytes: u64,
    ) -> Result<Option<LocalClipboardData>, ReadSelectionError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_cmd(BackendCmd::ReadLocalSelection {
            max_bytes,
            reply: reply_tx,
        })
        .map_err(ReadSelectionError::Io)?;
        reply_rx
            .recv()
            .map_err(|_| ReadSelectionError::Io("Wayland clipboard thread closed".to_string()))?
    }

    fn set_remote_offer(&mut self, offer: OutboundOsOffer) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_cmd(BackendCmd::SetRemoteOffer {
            offer,
            reply: reply_tx,
        })?;
        reply_rx
            .recv()
            .map_err(|_| "Wayland clipboard thread closed".to_string())?
    }

    fn clear_remote_offer(&mut self) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_cmd(BackendCmd::ClearRemoteOffer { reply: reply_tx })?;
        reply_rx
            .recv()
            .map_err(|_| "Wayland clipboard thread closed".to_string())?
    }
}

impl Drop for WaylandClipboardBackend {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(BackendCmd::Shutdown);
        let _ = rustix::io::write(&self.wake_write_fd, &[1u8]);
        if let Some(h) = self.worker_thread.take() {
            let _ = h.join();
        }
    }
}

enum ActiveProtocol {
    Ext {
        manager: ext_data_control_manager_v1::ExtDataControlManagerV1,
        device: ext_data_control_device_v1::ExtDataControlDeviceV1,
    },
    Wlr {
        manager: zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        device: zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    },
}

enum OfferProxy {
    Ext(ext_data_control_offer_v1::ExtDataControlOfferV1),
    Wlr(zwlr_data_control_offer_v1::ZwlrDataControlOfferV1),
}

impl OfferProxy {
    fn receive(&self, mime_type: String, fd: std::os::fd::BorrowedFd<'_>) {
        match self {
            Self::Ext(o) => o.receive(mime_type, fd),
            Self::Wlr(o) => o.receive(mime_type, fd),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(o) => o.destroy(),
            Self::Wlr(o) => o.destroy(),
        }
    }
}

enum SourceProxy {
    Ext(ext_data_control_source_v1::ExtDataControlSourceV1),
    Wlr(zwlr_data_control_source_v1::ZwlrDataControlSourceV1),
}

impl SourceProxy {
    fn destroy(&self) {
        match self {
            Self::Ext(s) => s.destroy(),
            Self::Wlr(s) => s.destroy(),
        }
    }
}

struct ActiveSourceEntry {
    proxy: SourceProxy,
    offer: OutboundOsOffer,
}

struct CurrentOffer {
    proxy: OfferProxy,
    mimes: Vec<String>,
}

struct WaylandState {
    owner_mime: String,
    events_tx: mpsc::Sender<BackendEvent>,
    logger: LogSink,
    seat: Option<wl_seat::WlSeat>,
    ext_manager: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    wlr_manager: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    backend_proto: Option<ActiveProtocol>,
    initial_roundtrip_done: bool,
    device_finished: bool,
    pending_offers: HashMap<ObjectId, Vec<String>>,
    current_offer: Option<CurrentOffer>,
    active_sources: HashMap<ObjectId, Arc<ActiveSourceEntry>>,
    next_clear_seq: u64,
    pending_self_clear_barriers: VecDeque<u64>,
    active_workers: Arc<AtomicUsize>,
    stop_workers: Arc<AtomicBool>,
}

impl WaylandState {
    fn new(owner_mime: String, events_tx: mpsc::Sender<BackendEvent>, logger: LogSink) -> Self {
        Self {
            owner_mime,
            events_tx,
            logger,
            seat: None,
            ext_manager: None,
            wlr_manager: None,
            backend_proto: None,
            initial_roundtrip_done: false,
            device_finished: false,
            pending_offers: HashMap::new(),
            current_offer: None,
            active_sources: HashMap::new(),
            next_clear_seq: 0,
            pending_self_clear_barriers: VecDeque::new(),
            active_workers: Arc::new(AtomicUsize::new(0)),
            stop_workers: Arc::new(AtomicBool::new(false)),
        }
    }

    fn on_data_offer(&mut self, id: ObjectId) {
        self.pending_offers.insert(id, Vec::new());
    }

    fn on_offer_mime(&mut self, id: &ObjectId, mime_type: String) {
        if let Some(mimes) = self.pending_offers.get_mut(id) {
            mimes.push(mime_type);
        }
    }

    fn on_primary_selection(&mut self, offer: Option<OfferProxy>, id: Option<ObjectId>) {
        // Never touch PRIMARY selection; just drop and destroy any offered handle.
        if let Some(id) = id {
            self.pending_offers.remove(&id);
        }
        if let Some(o) = offer {
            o.destroy();
        }
    }

    fn on_selection(&mut self, offer: Option<(OfferProxy, ObjectId)>) {
        if let Some(prev) = self.current_offer.take() {
            prev.proxy.destroy();
        }
        match offer {
            Some((proxy, id)) => {
                let mimes = self.pending_offers.remove(&id).unwrap_or_default();
                if mimes.iter().any(|m| m == &self.owner_mime) {
                    // Self-selection echo: destroy our read offer proxy and do not notify engine.
                    proxy.destroy();
                    return;
                }
                self.current_offer = Some(CurrentOffer { proxy, mimes });
                if self.initial_roundtrip_done {
                    let _ = self.events_tx.send(BackendEvent::LocalSelectionChanged);
                }
            }
            None => {
                if !self.pending_self_clear_barriers.is_empty() {
                    return;
                }
                if self.initial_roundtrip_done {
                    let _ = self.events_tx.send(BackendEvent::LocalSelectionCleared);
                }
            }
        }
    }

    fn on_source_send(&self, source_id: &ObjectId, mime_type: String, fd: OwnedFd) {
        let Some(entry) = self.active_sources.get(source_id).cloned() else {
            drop(fd);
            return;
        };

        if mime_type == self.owner_mime {
            self.spawn_write_bytes(fd, b"1".to_vec());
            return;
        }
        if mime_type == MIME_SECRET_HINT && entry.offer.secret {
            self.spawn_write_bytes(fd, SECRET_HINT_VALUE.to_vec());
            return;
        }

        let Some(fmt) = ClipboardFormat::from_linux_mime(&mime_type) else {
            drop(fd);
            return;
        };
        if let Some(inline) = entry.offer.inline_payloads.get(&fmt) {
            self.spawn_write_bytes(fd, inline.clone());
            return;
        }
        if !entry.offer.formats.iter().any(|(f, _)| *f == fmt) {
            drop(fd);
            return;
        }

        // Lazy fetch on a dedicated worker with bounded wait so the Wayland loop never blocks.
        if self.active_workers.load(Ordering::Acquire) >= MAX_CONCURRENT_WORKERS {
            (self.logger)("clipboard: worker limit reached; dropping lazy send request");
            drop(fd);
            return;
        }
        let offer_id = entry.offer.offer_id;
        let events_tx = self.events_tx.clone();
        let active_workers = Arc::clone(&self.active_workers);
        let stop_workers = Arc::clone(&self.stop_workers);
        let logger = Arc::clone(&self.logger);
        active_workers.fetch_add(1, Ordering::AcqRel);
        let spawn_res = thread::Builder::new()
            .name("omniput-clip-send".to_string())
            .spawn(move || {
                let _guard = WorkerCountGuard(active_workers);
                if stop_workers.load(Ordering::Acquire) {
                    drop(fd);
                    return;
                }
                let (reply_tx, reply_rx) = mpsc::channel();
                if events_tx
                    .send(BackendEvent::FetchFormat {
                        offer_id,
                        format: fmt,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    drop(fd);
                    return;
                }
                match reply_rx.recv_timeout(WORKER_FETCH_WAIT) {
                    Ok(Ok(bytes)) => {
                        write_fd_bounded(fd, &bytes, WRITE_PIPE_TIMEOUT);
                    }
                    Ok(Err(reason)) => {
                        logger(&format!(
                            "clipboard: closing paste fd after fetch failure ({reason})"
                        ));
                        drop(fd);
                    }
                    Err(err) => {
                        logger(&format!(
                            "clipboard: closing paste fd after bounded wait ({err})"
                        ));
                        drop(fd);
                    }
                }
            });
        if spawn_res.is_err() {
            self.active_workers.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn spawn_write_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        if self.active_workers.load(Ordering::Acquire) >= MAX_CONCURRENT_WORKERS {
            write_fd_bounded(fd, &bytes, Duration::from_millis(200));
            return;
        }
        let active_workers = Arc::clone(&self.active_workers);
        active_workers.fetch_add(1, Ordering::AcqRel);
        let spawn_res = thread::Builder::new()
            .name("omniput-clip-write".to_string())
            .spawn(move || {
                let _guard = WorkerCountGuard(active_workers);
                write_fd_bounded(fd, &bytes, WRITE_PIPE_TIMEOUT);
            });
        if spawn_res.is_err() {
            self.active_workers.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn on_source_cancelled(&mut self, source_id: &ObjectId) {
        if let Some(entry) = self.active_sources.remove(source_id) {
            entry.proxy.destroy();
        }
    }
}

struct WorkerCountGuard(Arc<AtomicUsize>);

impl Drop for WorkerCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn run_wayland_thread(
    conn: Connection,
    display: wl_display::WlDisplay,
    mut queue: EventQueue<WaylandState>,
    qh: QueueHandle<WaylandState>,
    mut state: WaylandState,
    cmd_rx: mpsc::Receiver<BackendCmd>,
    wake_read_fd: OwnedFd,
) -> Result<(), String> {
    loop {
        queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("Wayland dispatch failed: {e}"))?;
        if state.device_finished {
            return Err("Wayland data-control device finished".to_string());
        }

        // Drain any pending commands from ClipboardEngine.
        let mut should_exit = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BackendCmd::ReadLocalSelection { max_bytes, reply } => {
                    handle_read_local_selection(&conn, &state, max_bytes, reply);
                }
                BackendCmd::SetRemoteOffer { offer, reply } => {
                    let res = handle_set_remote_offer(&qh, &mut state, offer);
                    let _ = reply.send(res);
                }
                BackendCmd::ClearRemoteOffer { reply } => {
                    let res = handle_clear_remote_offer(&display, &qh, &mut state);
                    let _ = reply.send(res);
                }
                BackendCmd::Shutdown => {
                    should_exit = true;
                    break;
                }
            }
        }
        if should_exit {
            state.stop_workers.store(true, Ordering::Release);
            return Ok(());
        }

        queue
            .flush()
            .map_err(|e| format!("Wayland connection flush failed: {e}"))?;

        if let Some(guard) = queue.prepare_read() {
            let conn_fd = guard.connection_fd();
            let mut fds = [
                PollFd::new(&conn_fd, PollFlags::IN | PollFlags::ERR | PollFlags::HUP),
                PollFd::new(&wake_read_fd, PollFlags::IN),
            ];
            loop {
                match rustix::event::poll(&mut fds, Option::<&Timespec>::None) {
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => {
                        drop(guard);
                        return Err(format!("Wayland poll failed: {err}"));
                    }
                }
            }

            if !fds[1].revents().is_empty() {
                drain_pipe(&wake_read_fd);
            }

            let conn_revents = fds[0].revents();
            if conn_revents.contains(PollFlags::ERR) && !conn_revents.contains(PollFlags::IN) {
                drop(guard);
                return Err("Wayland compositor socket error".to_string());
            }
            if !conn_revents.is_empty() {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(io_err))
                        if io_err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(err) => {
                        return Err(format!("Wayland compositor connection closed: {err}"));
                    }
                }
            } else {
                drop(guard);
            }
        }
    }
}

fn handle_set_remote_offer(
    qh: &QueueHandle<WaylandState>,
    state: &mut WaylandState,
    offer: OutboundOsOffer,
) -> Result<(), String> {
    let proto = state
        .backend_proto
        .as_ref()
        .ok_or_else(|| "Wayland data-control protocol not initialized".to_string())?;

    let mimes_to_offer = build_advertised_mimes(state, &offer);

    match proto {
        ActiveProtocol::Ext { manager, device } => {
            let source = manager.create_data_source(qh, ());
            for mime in mimes_to_offer {
                source.offer(mime);
            }
            let id = source.id();
            device.set_selection(Some(&source));
            state.active_sources.insert(
                id,
                Arc::new(ActiveSourceEntry {
                    proxy: SourceProxy::Ext(source),
                    offer,
                }),
            );
        }
        ActiveProtocol::Wlr { manager, device } => {
            let source = manager.create_data_source(qh, ());
            for mime in mimes_to_offer {
                source.offer(mime);
            }
            let id = source.id();
            device.set_selection(Some(&source));
            state.active_sources.insert(
                id,
                Arc::new(ActiveSourceEntry {
                    proxy: SourceProxy::Wlr(source),
                    offer,
                }),
            );
        }
    }
    Ok(())
}

fn build_advertised_mimes(state: &WaylandState, offer: &OutboundOsOffer) -> Vec<String> {
    let mut mimes = Vec::new();
    mimes.push(state.owner_mime.clone());
    if offer.secret {
        mimes.push(MIME_SECRET_HINT.to_string());
    }
    for (fmt, _) in &offer.formats {
        match fmt {
            ClipboardFormat::Text => {
                for alias in LINUX_TEXT_MIME_ALIASES {
                    mimes.push((*alias).to_string());
                }
            }
            ClipboardFormat::Html => {
                mimes.push(MIME_HTML.to_string());
            }
            ClipboardFormat::ImagePng => {
                mimes.push(MIME_IMAGE_PNG.to_string());
            }
        }
    }
    mimes
}

fn handle_clear_remote_offer(
    display: &wl_display::WlDisplay,
    qh: &QueueHandle<WaylandState>,
    state: &mut WaylandState,
) -> Result<(), String> {
    let proto = state
        .backend_proto
        .as_ref()
        .ok_or_else(|| "Wayland data-control protocol not initialized".to_string())?;

    state.next_clear_seq = state.next_clear_seq.saturating_add(1);
    let seq = state.next_clear_seq;
    state.pending_self_clear_barriers.push_back(seq);
    let _cb = display.sync(qh, ClearSyncTag(seq));

    match proto {
        ActiveProtocol::Ext { device, .. } => device.set_selection(None),
        ActiveProtocol::Wlr { device, .. } => device.set_selection(None),
    }
    Ok(())
}

enum ReadKind {
    SecretHint,
    Text,
    Html,
    Image { mime: String },
}

fn handle_read_local_selection(
    conn: &Connection,
    state: &WaylandState,
    max_bytes: u64,
    reply: mpsc::Sender<Result<Option<LocalClipboardData>, ReadSelectionError>>,
) {
    let Some(cur) = &state.current_offer else {
        let _ = reply.send(Ok(None));
        return;
    };

    let mut targets: Vec<(ReadKind, String)> = Vec::new();
    if let Some(m) = cur.mimes.iter().find(|m| m.as_str() == MIME_SECRET_HINT) {
        targets.push((ReadKind::SecretHint, m.clone()));
    }
    if let Some(m) = pick_mime(&cur.mimes, LINUX_TEXT_READ_PRIORITY) {
        targets.push((ReadKind::Text, m));
    }
    if let Some(m) = pick_mime(&cur.mimes, LINUX_HTML_READ_PRIORITY) {
        targets.push((ReadKind::Html, m));
    }
    if let Some(m) = cur
        .mimes
        .iter()
        .find(|m| m.eq_ignore_ascii_case(MIME_IMAGE_PNG))
    {
        targets.push((ReadKind::Image { mime: m.clone() }, m.clone()));
    } else if let Some(m) = cur
        .mimes
        .iter()
        .find(|m| image_format_from_mime(m).is_some())
    {
        targets.push((ReadKind::Image { mime: m.clone() }, m.clone()));
    }

    if targets.is_empty() {
        let _ = reply.send(Ok(None));
        return;
    }

    let mut pending_reads: Vec<(ReadKind, OwnedFd)> = Vec::with_capacity(targets.len());
    for (kind, mime) in targets {
        let Ok((rd_fd, wr_fd)) = create_pipe_cloexec() else {
            let _ = reply.send(Err(ReadSelectionError::Io(
                "failed to create pipe for clipboard read".to_string(),
            )));
            return;
        };
        cur.proxy.receive(mime, wr_fd.as_fd());
        drop(wr_fd);
        pending_reads.push((kind, rd_fd));
    }

    if let Err(err) = conn.flush() {
        let _ = reply.send(Err(ReadSelectionError::Io(format!(
            "Wayland flush failed during clipboard read: {err}"
        ))));
        return;
    }

    // Read pipes off the Wayland thread so the EventQueue never blocks.
    let _ = thread::Builder::new()
        .name("omniput-clip-read".to_string())
        .spawn(move || {
            let mut secret = false;
            let mut formats = std::collections::BTreeMap::new();

            // Drain every pipe concurrently: a source may write the formats in
            // any order (and serially), so reading one pipe to EOF before the
            // next deadlocks once a later format fills its pipe buffer.
            let drained: Vec<(ReadKind, Result<Vec<u8>, ReadPipeError>)> = thread::scope(|scope| {
                let handles: Vec<_> = pending_reads
                    .into_iter()
                    .map(|(kind, fd)| {
                        let limit = match kind {
                            ReadKind::SecretHint => 128,
                            _ => max_bytes,
                        };
                        let handle =
                            scope.spawn(move || read_fd_bounded(fd, limit, READ_PIPE_TIMEOUT));
                        (kind, handle)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(kind, handle)| {
                        let res = handle.join().unwrap_or_else(|_| {
                            Err(ReadPipeError::Io(
                                "clipboard pipe reader panicked".to_string(),
                            ))
                        });
                        (kind, res)
                    })
                    .collect()
            });

            for (kind, read) in drained {
                let raw = match read {
                    Ok(bytes) => bytes,
                    Err(ReadPipeError::TooLarge(size)) => {
                        let fmt = match kind {
                            ReadKind::Text => Some(ClipboardFormat::Text),
                            ReadKind::Html => Some(ClipboardFormat::Html),
                            ReadKind::Image { .. } => Some(ClipboardFormat::ImagePng),
                            ReadKind::SecretHint => None,
                        };
                        let _ = reply.send(Err(ReadSelectionError::TooLarge {
                            format: fmt,
                            size,
                            max_bytes,
                        }));
                        return;
                    }
                    Err(ReadPipeError::Io(err)) => {
                        let _ = reply.send(Err(ReadSelectionError::Io(err)));
                        return;
                    }
                };

                match kind {
                    ReadKind::SecretHint => {
                        if is_secret_hint_value(&raw) {
                            secret = true;
                        }
                    }
                    ReadKind::Text => match normalize_text(&raw, max_bytes) {
                        Ok(norm) => {
                            formats.insert(ClipboardFormat::Text, norm);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(ReadSelectionError::Format(e)));
                            return;
                        }
                    },
                    ReadKind::Html => match normalize_html(&raw, max_bytes) {
                        Ok(norm) => {
                            formats.insert(ClipboardFormat::Html, norm);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(ReadSelectionError::Format(e)));
                            return;
                        }
                    },
                    ReadKind::Image { mime } => {
                        let norm_res = if mime.eq_ignore_ascii_case(MIME_IMAGE_PNG) {
                            validate_png_bytes(&raw, max_bytes)
                        } else {
                            normalize_image_to_png(&raw, Some(&mime), max_bytes)
                        };
                        match norm_res {
                            Ok(png) => {
                                formats.insert(ClipboardFormat::ImagePng, png);
                            }
                            Err(omniput_clipboard_core::FormatError::TooLarge { size, .. })
                            | Err(omniput_clipboard_core::FormatError::DecodedTooLarge {
                                decoded_bytes: size,
                                ..
                            }) => {
                                let _ = reply.send(Err(ReadSelectionError::TooLarge {
                                    format: Some(ClipboardFormat::ImagePng),
                                    size,
                                    max_bytes,
                                }));
                                return;
                            }
                            Err(e) => {
                                let _ = reply.send(Err(ReadSelectionError::Format(e)));
                                return;
                            }
                        }
                    }
                }
            }

            if formats.is_empty() {
                let _ = reply.send(Ok(None));
            } else {
                let _ = reply.send(Ok(Some(LocalClipboardData { formats, secret })));
            }
        });
}

fn pick_mime(offered: &[String], priority: &[&str]) -> Option<String> {
    for want in priority {
        if let Some(found) = offered.iter().find(|m| m.eq_ignore_ascii_case(want)) {
            return Some(found.clone());
        }
    }
    None
}

enum ReadPipeError {
    TooLarge(u64),
    Io(String),
}

fn read_fd_bounded(
    fd: OwnedFd,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Vec<u8>, ReadPipeError> {
    if let Err(err) = set_nonblocking(&fd) {
        return Err(ReadPipeError::Io(err.to_string()));
    }
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    let deadline = Instant::now() + timeout;

    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                let next_len = (out.len() as u64).saturating_add(n as u64);
                if next_len > max_bytes {
                    return Err(ReadPipeError::TooLarge(next_len));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(ReadPipeError::Io(
                        "timed out reading clipboard pipe".to_string(),
                    ));
                }
                let ts = Timespec::try_from(rem).ok();
                let mut fds = [PollFd::new(
                    &file,
                    PollFlags::IN | PollFlags::HUP | PollFlags::ERR,
                )];
                match rustix::event::poll(&mut fds, ts.as_ref()) {
                    Ok(0) => {
                        return Err(ReadPipeError::Io(
                            "timed out reading clipboard pipe".to_string(),
                        ));
                    }
                    Ok(_) => continue,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => return Err(ReadPipeError::Io(e.to_string())),
                }
            }
            Err(err) => return Err(ReadPipeError::Io(err.to_string())),
        }
    }
}

fn write_fd_bounded(fd: OwnedFd, data: &[u8], timeout: Duration) {
    if set_nonblocking(&fd).is_err() {
        return;
    }
    let mut offset = 0usize;
    let deadline = Instant::now() + timeout;

    while offset < data.len() {
        match rustix::io::write(&fd, &data[offset..]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::AGAIN) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let ts = Timespec::try_from(rem).ok();
                let mut fds = [PollFd::new(&fd, PollFlags::OUT | PollFlags::ERR)];
                match rustix::event::poll(&mut fds, ts.as_ref()) {
                    Ok(0) => break,
                    Ok(_) => {
                        if fds[0].revents().contains(PollFlags::ERR) {
                            break;
                        }
                    }
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => break,
                }
            }
            Err(_) => break,
        }
    }
}

fn create_pipe_cloexec() -> Result<(OwnedFd, OwnedFd), WaylandClipboardError> {
    rustix::pipe::pipe_with(PipeFlags::CLOEXEC)
        .map_err(|e| WaylandClipboardError::Io(std::io::Error::from(e)))
}

fn create_nonblocking_pipe() -> Result<(OwnedFd, OwnedFd), WaylandClipboardError> {
    rustix::pipe::pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
        .map_err(|e| WaylandClipboardError::Io(std::io::Error::from(e)))
}

fn set_nonblocking(fd: &OwnedFd) -> std::io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(fd).map_err(std::io::Error::from)?;
    rustix::fs::fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(std::io::Error::from)
}

fn drain_pipe(fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        match rustix::io::read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

#[derive(Clone, Copy)]
struct ClearSyncTag(u64);

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(9), qh, ()));
                }
                "ext_data_control_manager_v1" if state.ext_manager.is_none() => {
                    state.ext_manager = Some(
                        registry
                            .bind::<ext_data_control_manager_v1::ExtDataControlManagerV1, _, _>(
                                name,
                                version.min(1),
                                qh,
                                (),
                            ),
                    );
                }
                "zwlr_data_control_manager_v1" if state.wlr_manager.is_none() => {
                    state.wlr_manager = Some(
                        registry
                            .bind::<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, _, _>(
                                name,
                                version.min(2),
                                qh,
                                (),
                            ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ClearSyncTag> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        tag: &ClearSyncTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            while let Some(&front) = state.pending_self_clear_barriers.front() {
                if front <= tag.0 {
                    state.pending_self_clear_barriers.pop_front();
                } else {
                    break;
                }
            }
        }
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _: ext_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.on_data_offer(id.id());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(|o| {
                    let oid = o.id();
                    (OfferProxy::Ext(o), oid)
                }));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                let oid = id.as_ref().map(Proxy::id);
                state.on_primary_selection(id.map(OfferProxy::Ext), oid);
            }
            ext_data_control_device_v1::Event::Finished => {
                state.device_finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandState,
        ext_data_control_device_v1::ExtDataControlDeviceV1,
        [
            ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (
                ext_data_control_offer_v1::ExtDataControlOfferV1,
                ()
            )
        ]
    );
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.on_offer_mime(&offer.id(), mime_type);
        }
    }
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        source: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.on_source_send(&source.id(), mime_type, fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(&source.id());
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.on_data_offer(id.id());
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(|o| {
                    let oid = o.id();
                    (OfferProxy::Wlr(o), oid)
                }));
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                let oid = id.as_ref().map(Proxy::id);
                state.on_primary_selection(id.map(OfferProxy::Wlr), oid);
            }
            zwlr_data_control_device_v1::Event::Finished => {
                state.device_finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandState,
        zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        [
            zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (
                zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
                ()
            )
        ]
    );
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.on_offer_mime(&offer.id(), mime_type);
        }
    }
}

impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        source: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.on_source_send(&source.id(), mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(&source.id());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn validates_wayland_env_cases() {
        let missing = |_: &str| None;
        assert!(validate_wayland_env_with(missing).is_err());

        let rel_no_runtime = |k: &str| match k {
            "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
            _ => None,
        };
        assert!(validate_wayland_env_with(rel_no_runtime).is_err());

        let abs_no_runtime = |k: &str| match k {
            "WAYLAND_DISPLAY" => Some(OsString::from("/run/user/1000/wayland-1")),
            _ => None,
        };
        assert!(validate_wayland_env_with(abs_no_runtime).is_ok());

        let ok = HashMap::from([
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]);
        assert!(validate_wayland_env_with(|k| ok.get(k).map(OsString::from)).is_ok());
    }

    #[test]
    fn advertises_expected_linux_mimes_and_secret_hint() {
        let (tx, _rx) = mpsc::channel();
        let state = WaylandState::new(
            "application/x-omniput-owner-test".to_string(),
            tx,
            Arc::new(|_| {}),
        );
        let offer = OutboundOsOffer {
            offer_id: 1,
            formats: vec![
                (ClipboardFormat::Text, 5),
                (ClipboardFormat::Html, 10),
                (ClipboardFormat::ImagePng, 100),
            ],
            secret: true,
            inline_payloads: Default::default(),
        };
        let mimes = build_advertised_mimes(&state, &offer);
        assert!(mimes.contains(&"application/x-omniput-owner-test".to_string()));
        assert!(mimes.contains(&"x-kde-passwordManagerHint".to_string()));
        for alias in LINUX_TEXT_MIME_ALIASES {
            assert!(mimes.contains(&(*alias).to_string()));
        }
        assert!(mimes.contains(&"text/html".to_string()));
        assert!(mimes.contains(&"image/png".to_string()));
    }
}
