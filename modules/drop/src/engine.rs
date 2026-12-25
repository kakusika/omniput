//! Transfer engine bridging `omniput-module-sdk` (`send_message` + `send_blob`)
//! with the sender drop overlay and receiver floating card UI.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use omniput_ipc::IpcEndpoint;
use omniput_module_sdk::{
    BlobOutcome, LayoutDirection, LayoutPc, ModuleClient, ModuleEvent, ModuleOptions,
    ScreenOutputInfo, shared_borders,
};

use crate::config::{
    DROP_MODULE_NAME, DROP_PROTOCOL_VERSION, DropConfig, parse_and_validate_config,
};
use crate::protocol::DropWireMessage;
use crate::storage::{format_bytes, is_image_path, save_received_file};

static CARD_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropPeer {
    pub name: String,
    pub fingerprint: String,
}

/// A part of the screen border behind which an online PC takes files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropEdge {
    pub peer: DropPeer,
    pub side: LayoutDirection,
    /// The local display the border belongs to, in desktop coordinates.
    pub display: DisplayArea,
    /// Where the border part begins, counted from the display's top or left end.
    pub start: i32,
    pub length: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayArea {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl DropEdge {
    fn is_vertical(&self) -> bool {
        matches!(self.side, LayoutDirection::Left | LayoutDirection::Right)
    }

    /// The outermost `thickness` pixels, as x, y, width and height relative to
    /// the display.
    pub fn strip(&self, thickness: i32) -> (i32, i32, i32, i32) {
        let (w, h) = (self.display.width, self.display.height);
        match self.side {
            LayoutDirection::Left => (0, self.start, thickness, self.length),
            LayoutDirection::Right => (w - thickness, self.start, thickness, self.length),
            LayoutDirection::Up => (self.start, 0, self.length, thickness),
            LayoutDirection::Down => (self.start, h - thickness, self.length, thickness),
        }
    }

    /// Where along the display's border the point `(x, y)` of the strip lies.
    pub fn along(&self, x: i32, y: i32) -> i32 {
        self.start + if self.is_vertical() { y } else { x }
    }
}

/// The place on an edge where a file drag arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeSpot {
    pub edge: DropEdge,
    /// Distance from the display's top or left end.
    pub at: i32,
}

impl EdgeSpot {
    /// Whether the overlay opened here also lies at `at` of the same edge.
    #[cfg(any(target_os = "linux", test))]
    pub fn covers(&self, edge: &DropEdge, at: i32, width: i32, height: i32) -> bool {
        let (x, y) = self.overlay_origin(width, height);
        let (from, size) = if edge.is_vertical() {
            (y, height)
        } else {
            (x, width)
        };
        self.edge == *edge && (from..from + size).contains(&at)
    }

    /// Top-left corner, relative to the display, of a `width` x `height` overlay
    /// that lies against the edge with the spot in its middle.
    pub fn overlay_origin(&self, width: i32, height: i32) -> (i32, i32) {
        let (w, h) = (self.edge.display.width, self.edge.display.height);
        let centered = |size: i32, room: i32| (self.at - size / 2).clamp(0, (room - size).max(0));
        match self.edge.side {
            LayoutDirection::Left => (0, centered(height, h)),
            LayoutDirection::Right => (w - width, centered(height, h)),
            LayoutDirection::Up => (centered(width, w), 0),
            LayoutDirection::Down => (centered(width, w), h - height),
        }
    }
}

/// The edges behind which one of `peers` is waiting.
fn drop_edges(
    layout: &[LayoutPc],
    outputs: &[ScreenOutputInfo],
    peers: &[DropPeer],
) -> Vec<DropEdge> {
    shared_borders(layout)
        .into_iter()
        .filter_map(|border| {
            let peer = peers.iter().find(|p| p.fingerprint == border.peer)?;
            let output = outputs.iter().find(|o| o.name == border.display)?;
            Some(DropEdge {
                peer: peer.clone(),
                side: border.side,
                display: DisplayArea {
                    name: border.display,
                    x: output.x,
                    y: output.y,
                    width: output.width,
                    height: output.height,
                },
                start: border.start,
                length: border.length,
            })
        })
        .collect()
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
    /// Where dragged files open the overlay.
    pub edges: Vec<DropEdge>,
    pub sender_open: bool,
    /// Where a drag opened the overlay; `None` when it was opened by hand. Files
    /// then go to the PC behind that edge.
    pub sender_spot: Option<EdgeSpot>,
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
    OpenSenderAtEdge(EdgeSpot),
    CloseSender,
    CloseSenderIfIdle,
    QueueFiles(Vec<PathBuf>),
    /// Sends files to the PC with this fingerprint.
    SendFiles(Vec<PathBuf>, String),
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
            let mut layout: Vec<LayoutPc> = Vec::new();
            let mut outputs: Vec<ScreenOutputInfo> = Vec::new();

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
                                g.sender_spot = None;
                                g.status_error.clear();
                            }
                        }
                        EngineAction::OpenSenderAtEdge(spot) => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = true;
                                g.sender_spot = Some(spot);
                                g.status_error.clear();
                            }
                        }
                        EngineAction::CloseSender => {
                            if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = false;
                                g.sender_spot = None;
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
                                g.sender_spot = None;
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
                        EngineAction::SendFiles(paths, fingerprint) => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            let Some(valid) = regular_files(paths, &snap_worker) else {
                                continue;
                            };
                            let peer = snap_worker.lock().ok().and_then(|g| {
                                let mut peers = g.online_peers.iter();
                                peers.find(|p| p.fingerprint == fingerprint).cloned()
                            });
                            if let Some(peer) = peer {
                                send_files_to_peer(
                                    client.as_ref(),
                                    &cfg,
                                    &peer,
                                    &valid,
                                    &mut outbound,
                                    &snap_worker,
                                );
                            } else if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = true;
                                g.status_error = "That PC has gone offline.".to_string();
                            }
                        }
                        EngineAction::QueueFiles(paths) => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            let Some(valid) = regular_files(paths, &snap_worker) else {
                                continue;
                            };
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
                                            g.auto_send_single_peer = cfg.auto_send_single_peer;
                                        }
                                    }
                                }
                                ModuleEvent::LayoutChanged(next) => layout = next,
                                ModuleEvent::OutputsChanged(pc) if pc.is_local => {
                                    outputs = pc.outputs;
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
                                                    g.sender_spot = None;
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
                    if let Ok(mut g) = snap_worker.lock() {
                        g.edges = if cfg.enabled {
                            drop_edges(&layout, &outputs, &g.online_peers)
                        } else {
                            Vec::new()
                        };
                    }
                    notify();
                }
            }
        });

    EngineHandle { tx, snapshot }
}

/// The regular files among `paths`; without any, `None` after telling the user.
fn regular_files(paths: Vec<PathBuf>, snap: &Arc<Mutex<DropUiSnapshot>>) -> Option<Vec<PathBuf>> {
    let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if files.is_empty() {
        if let Ok(mut g) = snap.lock() {
            g.sender_open = true;
            g.status_error = "Only regular files can be sent.".to_string();
        }
        return None;
    }
    Some(files)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(side: LayoutDirection) -> DropEdge {
        DropEdge {
            peer: DropPeer {
                name: "win".into(),
                fingerprint: "fp".into(),
            },
            side,
            display: DisplayArea {
                name: "DP-3".into(),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            start: 100,
            length: 500,
        }
    }

    #[test]
    fn the_overlay_lies_against_the_edge_around_the_pointer() {
        let spot = |side, at| EdgeSpot {
            edge: edge(side),
            at,
        };
        let right = LayoutDirection::Right;
        assert_eq!(spot(right, 540).overlay_origin(360, 264), (1560, 408));
        // It never leaves the display.
        assert_eq!(spot(right, 10).overlay_origin(360, 264), (1560, 0));
        assert_eq!(spot(right, 1079).overlay_origin(360, 264), (1560, 816));
        let up = LayoutDirection::Up;
        assert_eq!(spot(up, 960).overlay_origin(360, 264), (780, 0));
        let open = spot(right, 540);
        assert!(open.covers(&edge(right), 410, 360, 264));
        assert!(!open.covers(&edge(right), 400, 360, 264));
        assert!(!open.covers(&edge(up), 540, 360, 264));
        assert_eq!(edge(right).strip(1), (1919, 100, 1, 500));
        assert_eq!(edge(right).along(0, 40), 140);
    }
}
