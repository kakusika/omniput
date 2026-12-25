//! Transfer engine bridging `omniput-module-sdk` (`send_message` + `send_blob`)
//! with the sender drop overlay and receiver floating card UI.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use omniput_ipc::IpcEndpoint;
use omniput_module_sdk::{BlobOutcome, ModuleClient, ModuleEvent, ModuleOptions};

use crate::config::{
    DROP_MODULE_NAME, DROP_PROTOCOL_VERSION, DropConfig, DropEdge, parse_and_validate_config,
};
use crate::protocol::DropWireMessage;
use crate::storage::{format_bytes, is_image_path, save_received_file};

static CARD_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropPeer {
    pub name: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedCard {
    pub id: u64,
    pub peer_name: String,
    pub file_name: String,
    pub size_label: String,
    pub saved_path: PathBuf,
    pub is_image: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DropUiSnapshot {
    pub enabled: bool,
    pub edge_trigger: DropEdge,
    pub sender_open: bool,
    pub sender_anchor_edge: Option<DropEdge>,
    pub online_peers: Vec<DropPeer>,
    pub auto_send_single_peer: bool,
    pub pending_files: Vec<PathBuf>,
    pub is_sending: bool,
    pub sending_label: String,
    pub sending_progress: f32,
    pub status_error: String,
    pub received_cards: Vec<ReceivedCard>,
}

#[derive(Debug, Clone)]
pub enum EngineAction {
    OpenSender,
    OpenSenderAtEdge(DropEdge),
    CloseSender,
    CloseSenderIfIdle,
    QueueFiles(Vec<PathBuf>),
    SendPendingToPeer(String),
    ClearPending,
    DismissCard(u64),
}

#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::Sender<EngineAction>,
    snapshot: Arc<Mutex<DropUiSnapshot>>,
}

impl EngineHandle {
    pub fn send(&self, action: EngineAction) {
        let _ = self.tx.send(action);
    }

    pub fn snapshot(&self) -> DropUiSnapshot {
        self.snapshot.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

struct PendingHeader {
    peer_name: String,
    file_name: String,
    is_image: bool,
}

struct OutboundTransfer {
    file_name: String,
    peer_name: String,
}

pub fn spawn_engine<F>(ipc_override: Option<IpcEndpoint>, on_update: F) -> EngineHandle
where
    F: Fn() + Send + Sync + 'static,
{
    let (tx, rx) = mpsc::channel::<EngineAction>();
    let snapshot = Arc::new(Mutex::new(DropUiSnapshot {
        enabled: true,
        edge_trigger: DropEdge::default(),
        auto_send_single_peer: true,
        ..Default::default()
    }));
    let snap_worker = Arc::clone(&snapshot);
    let notify = Arc::new(on_update);

    let _ = std::thread::Builder::new()
        .name("drop-engine".into())
        .spawn(move || {
            let mut options = ModuleOptions::new(DROP_MODULE_NAME, DROP_PROTOCOL_VERSION)
                .with_validator(|sec| parse_and_validate_config(sec).err().unwrap_or_default());
            if let Some(ep) = ipc_override {
                options = options.with_endpoint(ep);
            }

            let client = ModuleClient::connect(options).ok();
            let mut cfg = DropConfig::default();
            let mut pending_headers: HashMap<(String, u64), PendingHeader> = HashMap::new();
            let mut pending_blobs: HashMap<(String, u64), (String, Vec<u8>)> = HashMap::new();
            let mut outbound: HashMap<u64, OutboundTransfer> = HashMap::new();

            let refresh_peers =
                |client: Option<&ModuleClient>, snap: &Arc<Mutex<DropUiSnapshot>>| {
                    let peers = client
                        .map(|c| {
                            c.peers_with_module()
                                .into_iter()
                                .filter(|p| p.connected)
                                .map(|p| DropPeer {
                                    name: p.name,
                                    fingerprint: p.fingerprint,
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if let Ok(mut g) = snap.lock() {
                        g.online_peers = peers;
                    }
                };

            refresh_peers(client.as_ref(), &snap_worker);
            notify();

            loop {
                let mut changed = false;

                // 1. Drain UI/control actions.
                while let Ok(action) = rx.try_recv() {
                    changed = true;
                    match action {
                        EngineAction::OpenSender => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = true;
                                g.sender_anchor_edge = None;
                                g.status_error.clear();
                            }
                        }
                        EngineAction::OpenSenderAtEdge(edge) => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = true;
                                g.sender_anchor_edge = Some(edge);
                                g.status_error.clear();
                            }
                        }
                        EngineAction::CloseSender => {
                            if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = false;
                                g.sender_anchor_edge = None;
                                g.pending_files.clear();
                                g.status_error.clear();
                            }
                        }
                        EngineAction::CloseSenderIfIdle => {
                            if let Ok(mut g) = snap_worker.lock()
                                && g.pending_files.is_empty()
                                && !g.is_sending
                            {
                                g.sender_open = false;
                                g.sender_anchor_edge = None;
                                g.status_error.clear();
                            }
                        }
                        EngineAction::ClearPending => {
                            if let Ok(mut g) = snap_worker.lock() {
                                g.pending_files.clear();
                                g.status_error.clear();
                            }
                        }
                        EngineAction::DismissCard(card_id) => {
                            if let Ok(mut g) = snap_worker.lock() {
                                g.received_cards.retain(|c| c.id != card_id);
                            }
                        }
                        EngineAction::QueueFiles(paths) => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            let valid: Vec<PathBuf> =
                                paths.into_iter().filter(|p| p.is_file()).collect();
                            if valid.is_empty() {
                                if let Ok(mut g) = snap_worker.lock() {
                                    g.status_error = "Only regular files can be sent.".to_string();
                                }
                                continue;
                            }
                            let peers = snap_worker
                                .lock()
                                .map(|g| g.online_peers.clone())
                                .unwrap_or_default();

                            if peers.is_empty() {
                                if let Ok(mut g) = snap_worker.lock() {
                                    g.sender_open = true;
                                    g.pending_files = valid;
                                    g.status_error =
                                        "No online peer is running omniput-drop.".to_string();
                                }
                            } else if peers.len() == 1 && cfg.auto_send_single_peer {
                                send_files_to_peer(
                                    client.as_ref(),
                                    &cfg,
                                    &peers[0],
                                    &valid,
                                    &mut outbound,
                                    &snap_worker,
                                );
                            } else if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = true;
                                g.pending_files = valid;
                                g.status_error.clear();
                            }
                        }
                        EngineAction::SendPendingToPeer(fp) => {
                            let (files, peer_opt) = snap_worker
                                .lock()
                                .map(|mut g| {
                                    let p = g
                                        .online_peers
                                        .iter()
                                        .find(|p| p.fingerprint == fp)
                                        .cloned();
                                    let f = std::mem::take(&mut g.pending_files);
                                    (f, p)
                                })
                                .unwrap_or_default();
                            if let Some(peer) = peer_opt
                                && !files.is_empty()
                            {
                                send_files_to_peer(
                                    client.as_ref(),
                                    &cfg,
                                    &peer,
                                    &files,
                                    &mut outbound,
                                    &snap_worker,
                                );
                            }
                        }
                    }
                }

                // 2. Poll SDK events with a short timeout so UI actions stay snappy.
                if let Some(c) = client.as_ref() {
                    match c.recv_event_timeout(Duration::from_millis(40)) {
                        Ok(ev) => {
                            changed = true;
                            match ev {
                                ModuleEvent::ConfigUpdated(sec) => {
                                    if let Ok(next_cfg) = parse_and_validate_config(&sec) {
                                        cfg = next_cfg;
                                        if let Ok(mut g) = snap_worker.lock() {
                                            g.enabled = cfg.enabled;
                                            g.edge_trigger = cfg.edge_trigger;
                                            g.auto_send_single_peer = cfg.auto_send_single_peer;
                                        }
                                    }
                                }
                                ModuleEvent::PeerPresence { .. }
                                | ModuleEvent::ConnectionState(_) => {
                                    refresh_peers(Some(c), &snap_worker);
                                }
                                ModuleEvent::MessageReceived {
                                    peer_name,
                                    peer_fingerprint,
                                    payload,
                                } => {
                                    if let Ok(msg) = DropWireMessage::decode(&payload) {
                                        match msg {
                                            DropWireMessage::Header {
                                                transfer_id,
                                                file_name,
                                                is_image,
                                                ..
                                            } => {
                                                let key = (peer_fingerprint.clone(), transfer_id);
                                                if let Some((bn, data)) = pending_blobs.remove(&key)
                                                {
                                                    finish_inbound_file(
                                                        Some(c),
                                                        &cfg,
                                                        &peer_fingerprint,
                                                        &bn,
                                                        transfer_id,
                                                        &file_name,
                                                        is_image,
                                                        &data,
                                                        &snap_worker,
                                                    );
                                                } else {
                                                    pending_headers.insert(
                                                        key,
                                                        PendingHeader {
                                                            peer_name,
                                                            file_name,
                                                            is_image,
                                                        },
                                                    );
                                                }
                                            }
                                            DropWireMessage::Saved { transfer_id, .. } => {
                                                outbound.remove(&transfer_id);
                                                if outbound.is_empty()
                                                    && let Ok(mut g) = snap_worker.lock()
                                                {
                                                    g.is_sending = false;
                                                    g.sending_label.clear();
                                                    g.sending_progress = 0.0;
                                                    g.sender_open = false;
                                                    g.sender_anchor_edge = None;
                                                }
                                            }
                                            DropWireMessage::Failed {
                                                transfer_id,
                                                reason,
                                            } => {
                                                outbound.remove(&transfer_id);
                                                if let Ok(mut g) = snap_worker.lock() {
                                                    g.is_sending = false;
                                                    g.status_error = format!(
                                                        "Receiver failed to save file: {reason}"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                ModuleEvent::BlobProgress {
                                    transfer_id,
                                    is_outbound,
                                    bytes_transferred,
                                    total_bytes,
                                    ..
                                } => {
                                    if is_outbound && let Some(out) = outbound.get(&transfer_id) {
                                        let frac = if total_bytes > 0 {
                                            (bytes_transferred as f32 / total_bytes as f32)
                                                .clamp(0.0, 1.0)
                                        } else {
                                            0.0
                                        };
                                        if let Ok(mut g) = snap_worker.lock() {
                                            g.is_sending = true;
                                            g.sending_label = format!(
                                                "Sending {} to {}...",
                                                out.file_name, out.peer_name
                                            );
                                            g.sending_progress = frac;
                                        }
                                    }
                                }
                                ModuleEvent::BlobReceived {
                                    transfer_id,
                                    peer_name,
                                    peer_fingerprint,
                                    data,
                                } => {
                                    let key = (peer_fingerprint.clone(), transfer_id);
                                    if let Some(hdr) = pending_headers.remove(&key) {
                                        finish_inbound_file(
                                            Some(c),
                                            &cfg,
                                            &peer_fingerprint,
                                            &hdr.peer_name,
                                            transfer_id,
                                            &hdr.file_name,
                                            hdr.is_image,
                                            &data,
                                            &snap_worker,
                                        );
                                    } else {
                                        pending_blobs.insert(key, (peer_name, data));
                                    }
                                }
                                ModuleEvent::BlobFinished {
                                    transfer_id,
                                    is_outbound: true,
                                    outcome,
                                    reason,
                                    ..
                                } => {
                                    if outcome != BlobOutcome::Completed {
                                        outbound.remove(&transfer_id);
                                        if let Ok(mut g) = snap_worker.lock() {
                                            g.is_sending = false;
                                            g.status_error = if reason.is_empty() {
                                                format!("Transfer failed ({outcome:?})")
                                            } else {
                                                reason
                                            };
                                        }
                                    } else if outbound.len() <= 1
                                        && let Ok(mut g) = snap_worker.lock()
                                    {
                                        g.sending_progress = 1.0;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(50));
                }

                if changed {
                    notify();
                }
            }
        });

    EngineHandle { tx, snapshot }
}

fn send_files_to_peer(
    client: Option<&ModuleClient>,
    cfg: &DropConfig,
    peer: &DropPeer,
    files: &[PathBuf],
    outbound: &mut HashMap<u64, OutboundTransfer>,
    snap: &Arc<Mutex<DropUiSnapshot>>,
) {
    let Some(c) = client else {
        if let Ok(mut g) = snap.lock() {
            g.status_error = "Not connected to omniput-daemon.".to_string();
        }
        return;
    };

    for path in files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let data = match fs::read(path) {
            Ok(d) => d,
            Err(err) => {
                if let Ok(mut g) = snap.lock() {
                    g.status_error = format!("Failed to read {file_name}: {err}");
                }
                continue;
            }
        };
        if data.len() as u64 > cfg.max_bytes {
            if let Ok(mut g) = snap.lock() {
                g.status_error = format!(
                    "{file_name} exceeds limit ({})",
                    format_bytes(cfg.max_bytes)
                );
            }
            continue;
        }
        match c.send_blob(&peer.fingerprint, &data) {
            Ok(transfer_id) => {
                let header = DropWireMessage::Header {
                    transfer_id,
                    file_name: file_name.clone(),
                    size_bytes: data.len() as u64,
                    is_image: is_image_path(path),
                };
                if let Ok(encoded) = header.encode() {
                    let _ = c.send_message(&peer.fingerprint, &encoded);
                }
                outbound.insert(
                    transfer_id,
                    OutboundTransfer {
                        file_name: file_name.clone(),
                        peer_name: peer.name.clone(),
                    },
                );
                if let Ok(mut g) = snap.lock() {
                    g.sender_open = true;
                    g.is_sending = true;
                    g.sending_label = format!("Sending {file_name} to {}...", peer.name);
                    g.sending_progress = 0.0;
                    g.status_error.clear();
                }
            }
            Err(err) => {
                if let Ok(mut g) = snap.lock() {
                    g.status_error = format!("Failed to send {file_name}: {err}");
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_inbound_file(
    client: Option<&ModuleClient>,
    cfg: &DropConfig,
    peer_fingerprint: &str,
    peer_name: &str,
    transfer_id: u64,
    file_name: &str,
    is_image: bool,
    data: &[u8],
    snap: &Arc<Mutex<DropUiSnapshot>>,
) {
    let save_dir = cfg.resolved_save_dir();
    match save_received_file(&save_dir, file_name, data) {
        Ok(saved_path) => {
            let saved_name = saved_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(file_name)
                .to_string();
            if let Some(c) = client
                && let Ok(encoded) = (DropWireMessage::Saved {
                    transfer_id,
                    saved_name: saved_name.clone(),
                })
                .encode()
            {
                let _ = c.send_message(peer_fingerprint, &encoded);
            }
            let card = ReceivedCard {
                id: CARD_SEQ.fetch_add(1, Ordering::Relaxed),
                peer_name: peer_name.to_string(),
                file_name: saved_name,
                size_label: format_bytes(data.len() as u64),
                saved_path,
                is_image,
            };
            if let Ok(mut g) = snap.lock() {
                g.received_cards.insert(0, card);
                g.received_cards.truncate(5);
            }
        }
        Err(err) => {
            if let Some(c) = client
                && let Ok(encoded) = (DropWireMessage::Failed {
                    transfer_id,
                    reason: err.to_string(),
                })
                .encode()
            {
                let _ = c.send_message(peer_fingerprint, &encoded);
            }
        }
    }
}
