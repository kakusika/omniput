//! Local IPC server accepting client connections and dispatching incoming
//! requests and broadcast events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use omniput_proto::decode_client_message;
use omniput_proto::ipc_wire::ipc::{
    ClientMessage, DaemonMessage, DaemonResponse, ErrorResponse, IpcEvent, OkResponse,
    daemon_message, daemon_response,
};

use crate::endpoint::{IpcEndpoint, IpcError};
use crate::framing::write_ipc_frame;

#[cfg(unix)]
type PlatformListener = crate::unix::UnixIpcListener;
#[cfg(target_os = "windows")]
type PlatformListener = crate::win_pipe::PipeIpcListener;

pub(crate) type ClientCloser = Box<dyn Fn() + Send>;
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
}

struct ClientWriterQueue {
    tx: Option<mpsc::Sender<DaemonMessage>>,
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

    /// Pushes a subscription [`IpcEvent`] to this client, returning `false` if
    /// the client connection has closed.
    pub fn send_event(&self, ev: &IpcEvent) -> bool {
        let msg = DaemonMessage {
            kind: Some(daemon_message::Kind::Event(ev.clone())),
        };
        let guard = self.writer.lock().unwrap();
        if let Some(tx) = &guard.tx {
            tx.send(msg).is_ok()
        } else {
            false
        }
    }

    fn send(&self, msg: DaemonMessage) {
        let guard = self.writer.lock().unwrap();
        if let Some(tx) = &guard.tx {
            let _ = tx.send(msg);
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
                            closers_bg.lock().unwrap().insert(client_id, closer);

                            let (out_tx, out_rx) = mpsc::channel::<DaemonMessage>();
                            let handle = ClientHandle {
                                client_id,
                                writer: Arc::new(Mutex::new(ClientWriterQueue {
                                    tx: Some(out_tx),
                                })),
                            };

                            let writer_handle = thread::Builder::new()
                                .name("omniput-ipc-writer".to_string())
                                .spawn(move || {
                                    let mut scratch = Vec::with_capacity(256);
                                    while let Ok(msg) = out_rx.recv() {
                                        if write_ipc_frame(&mut writer, &msg, &mut scratch).is_err()
                                        {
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
