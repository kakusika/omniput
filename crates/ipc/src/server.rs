//! Local IPC server accepting client connections and dispatching incoming
//! requests and broadcast events.
//!
//! Each client has its own writer thread fed by an unbounded channel, so the
//! daemon never blocks on a client. Responses are request-driven and therefore
//! bounded by the client itself. Events are pushed by the daemon, so a client
//! that stops reading would grow its queue forever: the encoded bytes of
//! events queued but not yet written are counted, and a client whose backlog
//! would exceed [`MAX_IPC_OUTBOUND_EVENT_BYTES`] is disconnected on the spot.
//! Nothing waits; the decision is made from the backlog alone.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use omniput_proto::decode_client_message;
use omniput_proto::ipc_wire::ipc::{
    ClientMessage, DaemonMessage, DaemonResponse, ErrorResponse, IpcEvent, OkResponse,
    daemon_message, daemon_response,
};
use prost::Message;

use crate::endpoint::{IpcEndpoint, IpcError};
use crate::framing::write_ipc_frame;

#[cfg(unix)]
type PlatformListener = crate::unix::UnixIpcListener;
#[cfg(target_os = "windows")]
type PlatformListener = crate::win_pipe::PipeIpcListener;

/// Largest backlog of unwritten event bytes a client may have before it is
/// disconnected as not reading.
///
/// Module blob chunks are the heaviest event stream (paced at 8 MiB/s), so
/// this budget is one second of that stream: a client that is reading keeps
/// its backlog far below it, and one that has stopped reading is dropped
/// before it costs more than this in memory.
pub const MAX_IPC_OUTBOUND_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// Outcome of pushing an [`IpcEvent`] to a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendEventStatus {
    /// The event was queued for delivery.
    Sent,
    /// The client connection was already closed.
    Closed,
    /// The client was not reading: its event backlog would have exceeded
    /// [`MAX_IPC_OUTBOUND_EVENT_BYTES`], so it was disconnected.
    SlowSubscriberDropped,
}

pub(crate) type ClientCloser = Arc<dyn Fn() + Send + Sync>;
pub(crate) type AcceptedClient<R, W> = (R, W, ClientCloser);

/// An authenticated local IPC request paired with a handle to reply on the
/// originating client connection.
pub struct IncomingRequest {
    pub message: ClientMessage,
    pub reply: ClientHandle,
}

/// Thread-safe handle to a connected IPC client for sending responses and
/// subscription events.
#[derive(Clone)]
pub struct ClientHandle {
    client_id: u64,
    writer: Arc<Mutex<ClientWriterQueue>>,
    /// Encoded bytes of events queued but not yet written to the client.
    event_backlog: Arc<AtomicUsize>,
    closer: ClientCloser,
}

/// A queued frame with the event bytes it accounts for (0 for responses).
type Outbound = (DaemonMessage, usize);

struct ClientWriterQueue {
    tx: Option<mpsc::Sender<Outbound>>,
}

impl ClientHandle {
    /// Returns the server-assigned unique connection identifier for this client.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.client_id
    }

    /// Sends a [`DaemonResponse`] to this client.
    pub fn send_response(&self, resp: DaemonResponse) {
        self.send(DaemonMessage {
            kind: Some(daemon_message::Kind::Response(resp)),
        });
    }

    /// Sends a [`daemon_response::Result`] paired with `request_id`.
    pub fn send_result(&self, request_id: u64, result: daemon_response::Result) {
        self.send_response(DaemonResponse {
            request_id,
            result: Some(result),
        });
    }

    /// Sends an [`OkResponse`] for `request_id`.
    pub fn send_ok(&self, request_id: u64) {
        self.send_result(request_id, daemon_response::Result::Ok(OkResponse {}));
    }

    /// Sends an [`ErrorResponse`] for `request_id`.
    pub fn send_error(&self, request_id: u64, message: impl Into<String>) {
        self.send_error_response(
            request_id,
            ErrorResponse {
                message: message.into(),
                ..Default::default()
            },
        );
    }

    /// Sends a structured [`ErrorResponse`] for `request_id`.
    pub fn send_error_response(&self, request_id: u64, error: ErrorResponse) {
        self.send_result(request_id, daemon_response::Result::Error(error));
    }

    /// Pushes an [`IpcEvent`] to this client, returning `false` if the client
    /// is closed or was just disconnected for not reading.
    pub fn send_event(&self, ev: &IpcEvent) -> bool {
        self.send_event_checked(ev) == SendEventStatus::Sent
    }

    /// Pushes an [`IpcEvent`] to this client without ever blocking.
    ///
    /// If the client's unwritten event backlog would exceed
    /// [`MAX_IPC_OUTBOUND_EVENT_BYTES`], the client is disconnected instead and
    /// [`SendEventStatus::SlowSubscriberDropped`] is returned.
    pub fn send_event_checked(&self, ev: &IpcEvent) -> SendEventStatus {
        let msg = DaemonMessage {
            kind: Some(daemon_message::Kind::Event(ev.clone())),
        };
        let len = msg.encoded_len();
        let mut guard = self.writer.lock().unwrap();
        let Some(tx) = &guard.tx else {
            return SendEventStatus::Closed;
        };
        let backlog = self.event_backlog.fetch_add(len, Ordering::AcqRel) + len;
        if backlog > MAX_IPC_OUTBOUND_EVENT_BYTES {
            self.event_backlog.fetch_sub(len, Ordering::AcqRel);
            guard.tx = None;
            drop(guard);
            (self.closer)();
            return SendEventStatus::SlowSubscriberDropped;
        }
        if tx.send((msg, len)).is_err() {
            self.event_backlog.fetch_sub(len, Ordering::AcqRel);
            return SendEventStatus::Closed;
        }
        SendEventStatus::Sent
    }

    fn send(&self, msg: DaemonMessage) {
        let guard = self.writer.lock().unwrap();
        if let Some(tx) = &guard.tx {
            let _ = tx.send((msg, 0));
        }
    }

    fn close(&self) {
        let mut guard = self.writer.lock().unwrap();
        guard.tx.take();
    }
}

/// Multi-client local IPC server bound to a per-user [`IpcEndpoint`].
pub struct IpcServer {
    endpoint: IpcEndpoint,
    stop: Arc<AtomicBool>,
    listener_shutdown: Arc<dyn Fn() + Send + Sync>,
    accept_thread: Option<JoinHandle<()>>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    client_closers: Arc<Mutex<HashMap<u64, ClientCloser>>>,
}

impl IpcServer {
    /// Binds a local IPC listener at `endpoint` and forwards decoded
    /// [`IncomingRequest`]s onto `req_tx`.
    pub fn bind(
        endpoint: IpcEndpoint,
        req_tx: mpsc::Sender<IncomingRequest>,
    ) -> Result<Self, IpcError> {
        Self::bind_with_disconnect(endpoint, req_tx, None)
    }

    /// Binds a local IPC listener at `endpoint`, forwarding decoded requests to
    /// `req_tx` and disconnected `client_id` values to `disconnect_tx`.
    pub fn bind_with_disconnect(
        endpoint: IpcEndpoint,
        req_tx: mpsc::Sender<IncomingRequest>,
        disconnect_tx: Option<mpsc::Sender<u64>>,
    ) -> Result<Self, IpcError> {
        let listener = PlatformListener::bind(&endpoint)?;
        let listener_shutdown = listener.shutdown_handle();
        let stop = Arc::new(AtomicBool::new(false));
        let client_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let client_closers: Arc<Mutex<HashMap<u64, ClientCloser>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let next_client_id = AtomicU64::new(1);

        let stop_bg = Arc::clone(&stop);
        let clients_bg = Arc::clone(&client_threads);
        let closers_bg = Arc::clone(&client_closers);
        let accept_thread = thread::Builder::new()
            .name("omniput-ipc-accept".to_string())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok(Some((mut reader, mut writer, closer))) => {
                            if stop_bg.load(Ordering::Acquire) {
                                closer();
                                break;
                            }
                            let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                            closers_bg
                                .lock()
                                .unwrap()
                                .insert(client_id, Arc::clone(&closer));

                            let (out_tx, out_rx) = mpsc::channel::<Outbound>();
                            let event_backlog = Arc::new(AtomicUsize::new(0));
                            let handle = ClientHandle {
                                client_id,
                                writer: Arc::new(Mutex::new(ClientWriterQueue {
                                    tx: Some(out_tx),
                                })),
                                event_backlog: Arc::clone(&event_backlog),
                                closer,
                            };

                            let writer_handle = thread::Builder::new()
                                .name("omniput-ipc-writer".to_string())
                                .spawn(move || {
                                    let mut scratch = Vec::with_capacity(256);
                                    while let Ok((msg, len)) = out_rx.recv() {
                                        let res = write_ipc_frame(&mut writer, &msg, &mut scratch);
                                        event_backlog.fetch_sub(len, Ordering::AcqRel);
                                        if res.is_err() {
                                            break;
                                        }
                                    }
                                });

                            let req_tx_c = req_tx.clone();
                            let disconnect_tx_c = disconnect_tx.clone();
                            let handle_c = handle.clone();
                            let stop_c = Arc::clone(&stop_bg);
                            let closers_c = Arc::clone(&closers_bg);
                            let reader_handle = thread::Builder::new()
                                .name("omniput-ipc-reader".to_string())
                                .spawn(move || {
                                    let mut payload = Vec::with_capacity(256);
                                    while !stop_c.load(Ordering::Acquire) {
                                        match reader.read_frame(&mut payload) {
                                            Ok(true) => {
                                                if let Ok(msg) = decode_client_message(&payload)
                                                    && req_tx_c
                                                        .send(IncomingRequest {
                                                            message: msg,
                                                            reply: handle_c.clone(),
                                                        })
                                                        .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Ok(false) | Err(_) => break,
                                        }
                                    }
                                    handle_c.close();
                                    closers_c.lock().unwrap().remove(&client_id);
                                    if let Some(tx) = disconnect_tx_c {
                                        let _ = tx.send(client_id);
                                    }
                                    if let Ok(wh) = writer_handle {
                                        let _ = wh.join();
                                    }
                                });

                            if let Ok(rh) = reader_handle {
                                let mut threads = clients_bg.lock().unwrap();
                                threads.retain(|h| !h.is_finished());
                                threads.push(rh);
                            }
                        }
                        Ok(None) => break,
                        Err(_) if stop_bg.load(Ordering::Acquire) => break,
                        Err(_) => thread::sleep(std::time::Duration::from_millis(20)),
                    }
                }
            })?;

        Ok(Self {
            endpoint,
            stop,
            listener_shutdown,
            accept_thread: Some(accept_thread),
            client_threads,
            client_closers,
        })
    }

    /// Returns the endpoint this server is bound to.
    #[must_use]
    pub const fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    /// Stops accepting connections, closes active client streams, and joins all
    /// server threads. Safe to call multiple times (also invoked on drop).
    pub fn shutdown(&mut self) {
        if self.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        (self.listener_shutdown)();
        let closers = std::mem::take(&mut *self.client_closers.lock().unwrap());
        for (_, close) in closers {
            close();
        }
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles = std::mem::take(&mut *self.client_threads.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use omniput_proto::ipc_wire::ipc::{
        DaemonStoppingEvent, GetStatusRequest, ModuleNoticeEvent, SubscribeResponse,
        client_message, ipc_event,
    };

    use crate::client::IpcClient;
    use crate::framing::write_ipc_frame;

    fn temp_endpoint(tag: &str) -> (std::path::PathBuf, IpcEndpoint) {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omniput-ipc-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let ep = IpcEndpoint::from_path(dir.join("ipc.sock"));
        (dir, ep)
    }

    fn notice(bytes: usize) -> IpcEvent {
        IpcEvent {
            kind: Some(ipc_event::Kind::ModuleNotice(ModuleNoticeEvent {
                module_name: "test".to_string(),
                event_kind: "notice".to_string(),
                reason: "x".repeat(bytes),
                ..Default::default()
            })),
        }
    }

    #[test]
    fn client_that_stops_reading_is_dropped_without_blocking() {
        let (dir, ep) = temp_endpoint("frozen");
        let (req_tx, req_rx) = mpsc::channel();
        let (disc_tx, disc_rx) = mpsc::channel();
        let mut server =
            IpcServer::bind_with_disconnect(ep.clone(), req_tx, Some(disc_tx)).unwrap();

        // A raw client that sends one request and then never reads.
        let mut frozen = UnixStream::connect(ep.as_path()).unwrap();
        let req = ClientMessage {
            request_id: 1,
            kind: Some(client_message::Kind::GetStatus(GetStatusRequest {})),
        };
        write_ipc_frame(&mut frozen, &req, &mut Vec::new()).unwrap();
        let handle = req_rx.recv_timeout(Duration::from_secs(2)).unwrap().reply;

        // Pushing never blocks, so this loop ends by the budget, not by time.
        let ev = notice(32 * 1024);
        let mut sent = 0usize;
        let status = loop {
            match handle.send_event_checked(&ev) {
                SendEventStatus::Sent => sent += 1,
                other => break other,
            }
            assert!(
                sent <= 2 * MAX_IPC_OUTBOUND_EVENT_BYTES / (32 * 1024),
                "a client that never reads must be dropped once its backlog passes the budget"
            );
        };
        assert_eq!(status, SendEventStatus::SlowSubscriberDropped);
        assert_eq!(handle.send_event_checked(&ev), SendEventStatus::Closed);
        assert_eq!(
            disc_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            handle.id()
        );

        drop(frozen);
        server.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_client_receives_a_full_budget_burst_and_its_responses() {
        let (dir, ep) = temp_endpoint("burst");
        let (req_tx, req_rx) = mpsc::channel();
        let mut server = IpcServer::bind(ep.clone(), req_tx).unwrap();

        let sub_thread = thread::spawn(move || IpcClient::connect(&ep).unwrap().subscribe());
        let sub_req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let handle = sub_req.reply.clone();
        sub_req.reply.send_result(
            sub_req.message.request_id,
            daemon_response::Result::Subscribe(SubscribeResponse {}),
        );
        let sub = sub_thread.join().unwrap().unwrap();

        // A burst exactly as large as the budget is always accepted: the
        // backlog can never exceed what was pushed.
        let ev = notice(1024);
        let per_event = DaemonMessage {
            kind: Some(daemon_message::Kind::Event(ev.clone())),
        }
        .encoded_len();
        // Leave room for the trailing DaemonStopping event.
        let total = (MAX_IPC_OUTBOUND_EVENT_BYTES - 64) / per_event;
        for _ in 0..total {
            assert_eq!(handle.send_event_checked(&ev), SendEventStatus::Sent);
        }
        handle.send_event(&IpcEvent {
            kind: Some(ipc_event::Kind::DaemonStopping(DaemonStoppingEvent {})),
        });

        let (writer, events) = sub.split();
        let responder = thread::spawn(move || {
            let incoming = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            incoming.reply.send_ok(incoming.message.request_id);
        });
        writer
            .request(client_message::Kind::GetStatus(GetStatusRequest {}))
            .unwrap();
        responder.join().unwrap();

        for i in 0..total {
            let ev = events
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_or_else(|| panic!("missing burst event {i}"));
            assert!(matches!(ev.kind, Some(ipc_event::Kind::ModuleNotice(_))));
        }
        let last = events
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert!(matches!(
            last.kind,
            Some(ipc_event::Kind::DaemonStopping(_))
        ));

        drop(writer);
        drop(events);
        server.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
