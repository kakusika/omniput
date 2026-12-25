//! Transfer engine bridging `omniput-module-sdk` (`send_message` + `send_blob`)
//! with the sender drop overlay and receiver floating card UI.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use omniput_ipc::IpcEndpoint;
use omniput_module_sdk::{
    BlobOutcome, LayoutDirection, LayoutPc, ModuleClient, ModuleEvent, ModuleOptions,
    ScreenOutputInfo, shared_borders,
};

use crate::config::{
    DROP_MODULE_NAME, DROP_PROTOCOL_VERSION, DropConfig, parse_and_validate_config,
};
use crate::inbox::{Inbox, InboxFile};
use crate::protocol::{FileHeader, FileReply, decode_file, encode_file, new_file_id};
use crate::storage::{format_bytes, is_image_path};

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
    pub fn covers(&self, edge: &DropEdge, at: i32, (width, height): (i32, i32)) -> bool {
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

/// Where the card with the arrived files comes out: the edge facing the PC that
/// sent the newest one, or the right edge if no edge leads there any more.
fn inbox_spot(
    layout: &[LayoutPc],
    outputs: &[ScreenOutputInfo],
    inbox: &[InboxFile],
) -> Option<EdgeSpot> {
    let newest = inbox.first()?;
    let sender = DropPeer {
        name: newest.peer_name.clone(),
        fingerprint: newest.peer_fingerprint.clone(),
    };
    let facing = drop_edges(layout, outputs, std::slice::from_ref(&sender));
    let edge = facing.into_iter().max_by_key(|e| e.length).or_else(|| {
        let output = outputs.iter().find(|o| o.primary).or(outputs.first())?;
        Some(DropEdge {
            peer: sender,
            side: LayoutDirection::Right,
            display: DisplayArea {
                name: output.name.clone(),
                x: output.x,
                y: output.y,
                width: output.width,
                height: output.height,
            },
            start: 0,
            length: output.height,
        })
    })?;
    let at = edge.start + edge.length / 2;
    Some(EdgeSpot { edge, at })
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
    /// Everything dropped at the edge has arrived; the overlay may show that and
    /// close.
    pub sent: bool,
    /// Files that have arrived and wait to be dragged out, newest first.
    pub inbox: Vec<InboxFile>,
    pub inbox_spot: Option<EdgeSpot>,
    /// Why the last attempt to save failed.
    pub inbox_error: String,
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
    /// The arrived files with these IDs were dragged out.
    TakeFiles(Vec<String>),
    DiscardFiles(Vec<String>),
    /// Moves them to the download folder.
    SaveFiles(Vec<String>),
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

/// How often files that were dragged out long ago are looked for.
const CLEAN_INBOX_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long the other PC may take to save a file that has arrived.
const REPLY_WITHIN: Duration = Duration::from_secs(30);

struct OutboundFile {
    transfer_id: u64,
    file_name: String,
    peer: DropPeer,
    /// When all of it had arrived; now the reply is awaited.
    delivered: Option<Instant>,
}

/// Files on their way, by file ID. Every one of them ends: saved, failed, its
/// PC gone, or without an answer.
#[derive(Default)]
struct Outbound(HashMap<u64, OutboundFile>);

impl Outbound {
    fn by_transfer(&mut self, transfer_id: u64) -> Option<(&u64, &mut OutboundFile)> {
        self.0
            .iter_mut()
            .find(|(_, f)| f.transfer_id == transfer_id)
    }

    fn saved(&mut self, file_id: u64, snap: &Mutex<DropUiSnapshot>) {
        if self.0.remove(&file_id).is_none() || !self.0.is_empty() {
            return;
        }
        if let Ok(mut g) = snap.lock() {
            g.is_sending = false;
            g.sending_label.clear();
            g.sending_progress = 0.0;
            if g.sender_spot.is_some() {
                g.sent = true;
            } else {
                g.sender_open = false;
            }
        }
    }

    fn failed(&mut self, file_id: u64, reason: String, snap: &Mutex<DropUiSnapshot>) {
        if self.0.remove(&file_id).is_none() {
            return;
        }
        if let Ok(mut g) = snap.lock() {
            g.is_sending = !self.0.is_empty();
            g.status_error = reason;
        }
    }

    /// Gives up on files whose PC is gone or does not answer. Returns whether
    /// there were any.
    fn give_up(&mut self, online: &[DropPeer], now: Instant, snap: &Mutex<DropUiSnapshot>) -> bool {
        let lost: Vec<(u64, String)> = self
            .0
            .iter()
            .filter_map(|(&id, file)| {
                let name = &file.peer.name;
                if !online.contains(&file.peer) {
                    Some((id, format!("{name} has gone offline.")))
                } else if file.delivered.is_some_and(|at| now >= at + REPLY_WITHIN) {
                    let file = &file.file_name;
                    Some((id, format!("{name} did not confirm {file}.")))
                } else {
                    None
                }
            })
            .collect();
        let any = !lost.is_empty();
        for (id, reason) in lost {
            self.failed(id, reason, snap);
        }
        any
    }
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

            let inbox = Inbox::open();
            reload_inbox(&inbox, &snap_worker);
            let mut inbox_cleaned = Instant::now();

            let client = ModuleClient::connect(options).ok();
            let mut cfg = DropConfig::default();
            let mut outbound = Outbound::default();
            let mut layout: Vec<LayoutPc> = Vec::new();
            let mut outputs: Vec<ScreenOutputInfo> = Vec::new();

            let refresh_peers =
                |client: Option<&ModuleClient>, snap: &Arc<Mutex<DropUiSnapshot>>| {
                    let peers = client
                        .map(|c| {
                            c.peers_with_module()
                                .into_iter()
                                .filter(|p| {
                                    p.connected
                                        && p.has_module(DROP_MODULE_NAME)
                                            == Some(DROP_PROTOCOL_VERSION)
                                })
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
                                g.sent = false;
                                g.status_error.clear();
                            }
                        }
                        EngineAction::OpenSenderAtEdge(spot) => {
                            refresh_peers(client.as_ref(), &snap_worker);
                            if let Ok(mut g) = snap_worker.lock() {
                                g.sender_open = true;
                                g.sender_spot = Some(spot);
                                g.sent = false;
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
                                && !g.sent
                                && g.status_error.is_empty()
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
                        EngineAction::TakeFiles(ids) => {
                            ids.iter().for_each(|id| inbox.take(id));
                            reload_inbox(&inbox, &snap_worker);
                        }
                        EngineAction::SaveFiles(ids) => {
                            let mut error = None;
                            for file in inbox.load(SystemTime::now()) {
                                if ids.contains(&file.id)
                                    && let Err(err) = inbox.save(&file)
                                {
                                    error = Some(err);
                                }
                            }
                            reload_inbox(&inbox, &snap_worker);
                            if let Ok(mut g) = snap_worker.lock() {
                                g.inbox_error =
                                    error.map(|e| format!("Not saved: {e}")).unwrap_or_default();
                            }
                        }
                        EngineAction::DiscardFiles(ids) => {
                            ids.iter().for_each(|id| inbox.discard(id));
                            reload_inbox(&inbox, &snap_worker);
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
                                ModuleEvent::MessageReceived { payload, .. } => {
                                    match FileReply::decode(&payload) {
                                        Ok(FileReply::Saved { file_id }) => {
                                            outbound.saved(file_id, &snap_worker);
                                        }
                                        Ok(FileReply::Failed { file_id, reason }) => {
                                            let reason = format!("Could not be saved: {reason}");
                                            outbound.failed(file_id, reason, &snap_worker);
                                        }
                                        Err(_) => {}
                                    }
                                }
                                ModuleEvent::BlobProgress {
                                    transfer_id,
                                    is_outbound: true,
                                    bytes_transferred,
                                    total_bytes,
                                    ..
                                } => {
                                    if let Some((_, file)) = outbound.by_transfer(transfer_id)
                                        && let Ok(mut g) = snap_worker.lock()
                                    {
                                        g.sending_label = format!(
                                            "Sending {} to {}...",
                                            file.file_name, file.peer.name
                                        );
                                        g.sending_progress = if total_bytes > 0 {
                                            (bytes_transferred as f32 / total_bytes as f32)
                                                .clamp(0.0, 1.0)
                                        } else {
                                            0.0
                                        };
                                    }
                                }
                                ModuleEvent::BlobReceived {
                                    peer_name,
                                    peer_fingerprint,
                                    data,
                                    ..
                                } => {
                                    receive_file(
                                        c,
                                        &inbox,
                                        &peer_name,
                                        &peer_fingerprint,
                                        &data,
                                        &snap_worker,
                                    );
                                }
                                ModuleEvent::BlobFinished {
                                    transfer_id,
                                    is_outbound: true,
                                    outcome,
                                    reason,
                                    ..
                                } => {
                                    if let Some((&file_id, file)) =
                                        outbound.by_transfer(transfer_id)
                                    {
                                        if outcome == BlobOutcome::Completed {
                                            file.delivered = Some(Instant::now());
                                        } else {
                                            let reason = if reason.is_empty() {
                                                format!("Transfer failed ({outcome:?})")
                                            } else {
                                                reason
                                            };
                                            outbound.failed(file_id, reason, &snap_worker);
                                        }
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

                let online = snap_worker
                    .lock()
                    .map(|g| g.online_peers.clone())
                    .unwrap_or_default();
                if inbox_cleaned.elapsed() >= CLEAN_INBOX_EVERY {
                    inbox_cleaned = Instant::now();
                    reload_inbox(&inbox, &snap_worker);
                }
                changed |= outbound.give_up(&online, Instant::now(), &snap_worker);

                if changed {
                    if let Ok(mut g) = snap_worker.lock() {
                        g.edges = if cfg.enabled {
                            drop_edges(&layout, &outputs, &g.online_peers)
                        } else {
                            Vec::new()
                        };
                        g.inbox_spot = inbox_spot(&layout, &outputs, &g.inbox);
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
    outbound: &mut Outbound,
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
        let header = FileHeader {
            file_id: new_file_id(),
            file_name: file_name.clone(),
            is_image: is_image_path(path),
        };
        let Some(blob) = encode_file(&header, &data) else {
            if let Ok(mut g) = snap.lock() {
                g.status_error = "The file name is too long.".to_string();
            }
            continue;
        };
        match c.send_blob(&peer.fingerprint, &blob) {
            Ok(transfer_id) => {
                outbound.0.insert(
                    header.file_id,
                    OutboundFile {
                        transfer_id,
                        file_name: file_name.clone(),
                        peer: peer.clone(),
                        delivered: None,
                    },
                );
                if let Ok(mut g) = snap.lock() {
                    g.sender_open = true;
                    g.sent = false;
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

fn reload_inbox(inbox: &Inbox, snap: &Mutex<DropUiSnapshot>) {
    let files = inbox.load(SystemTime::now());
    if let Ok(mut g) = snap.lock() {
        g.inbox = files;
        g.inbox_error.clear();
    }
}

/// Takes in a file from another PC and tells that PC how it went.
fn receive_file(
    client: &ModuleClient,
    inbox: &Inbox,
    peer_name: &str,
    peer_fingerprint: &str,
    blob: &[u8],
    snap: &Mutex<DropUiSnapshot>,
) {
    let Some((header, data)) = decode_file(blob) else {
        return;
    };
    let file_id = header.file_id;
    let reply = match inbox.store(peer_name, peer_fingerprint, &header.file_name, data) {
        Ok(file) => {
            if let Ok(mut g) = snap.lock() {
                g.inbox.insert(0, file);
            }
            FileReply::Saved { file_id }
        }
        Err(err) => FileReply::Failed {
            file_id,
            reason: err.to_string(),
        },
    };
    if let Ok(encoded) = reply.encode() {
        let _ = client.send_message(peer_fingerprint, &encoded);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn edge(side: LayoutDirection) -> DropEdge {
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
        assert!(open.covers(&edge(right), 410, (360, 264)));
        assert!(!open.covers(&edge(right), 400, (360, 264)));
        assert!(!open.covers(&edge(up), 540, (360, 264)));
        assert_eq!(edge(right).strip(1), (1919, 100, 1, 500));
        assert_eq!(edge(right).along(0, 40), 140);
    }

    #[test]
    fn every_sent_file_comes_to_an_end() {
        let peer = edge(LayoutDirection::Right).peer;
        let online = [peer.clone()];
        let start = Instant::now();
        let snap = Mutex::new(DropUiSnapshot::default());
        let sending = |ids: &[u64], delivered| {
            let mut g = snap.lock().unwrap();
            *g = DropUiSnapshot {
                sender_open: true,
                sender_spot: Some(EdgeSpot {
                    edge: edge(LayoutDirection::Right),
                    at: 0,
                }),
                is_sending: true,
                ..DropUiSnapshot::default()
            };
            let file = |&id: &u64| {
                let file = OutboundFile {
                    transfer_id: id + 100,
                    file_name: "a".into(),
                    peer: peer.clone(),
                    delivered,
                };
                (id, file)
            };
            Outbound(ids.iter().map(file).collect())
        };
        let state = || {
            let g = snap.lock().unwrap();
            (g.is_sending, g.sent, !g.status_error.is_empty())
        };

        // Sent only when the last one is saved; unknown replies change nothing.
        let mut out = sending(&[1, 2], None);
        out.saved(1, &snap);
        out.saved(7, &snap);
        assert_eq!(state(), (true, false, false));
        out.saved(2, &snap);
        assert_eq!(state(), (false, true, false));

        // No answer.
        let mut out = sending(&[1], Some(start));
        assert!(!out.give_up(&online, start + REPLY_WITHIN / 2, &snap));
        assert!(out.give_up(&online, start + REPLY_WITHIN, &snap));
        assert_eq!(state(), (false, false, true));

        // The PC goes away in the middle of it.
        let mut out = sending(&[1], None);
        assert!(!out.give_up(&online, start, &snap));
        assert!(out.give_up(&[], start, &snap));
        assert_eq!(state(), (false, false, true));
    }
}
