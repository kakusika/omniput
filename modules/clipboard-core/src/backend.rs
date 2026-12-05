//! OS-independent clipboard backend seam and in-memory fake for tests.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use thiserror::Error;

use crate::format::{
    ClipboardFormat, FormatError, normalize_html, normalize_image_to_png, normalize_text,
    validate_png_bytes,
};

/// Normalized local clipboard contents read from the OS backend.
///
/// `Debug` intentionally redacts payload bytes so contents are never logged.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalClipboardData {
    pub formats: BTreeMap<ClipboardFormat, Vec<u8>>,
    pub secret: bool,
}

impl fmt::Debug for LocalClipboardData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lens: Vec<(ClipboardFormat, usize)> = self
            .formats
            .iter()
            .map(|(fmt, data)| (*fmt, data.len()))
            .collect();
        f.debug_struct("LocalClipboardData")
            .field("format_lens", &lens)
            .field("secret", &self.secret)
            .finish()
    }
}

/// Remote clipboard offer handed to the OS backend to advertise locally.
///
/// `Debug` intentionally redacts inline payload bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct OutboundOsOffer {
    pub offer_id: u64,
    pub formats: Vec<(ClipboardFormat, u64)>,
    pub secret: bool,
    pub inline_payloads: BTreeMap<ClipboardFormat, Vec<u8>>,
}

impl fmt::Debug for OutboundOsOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inline_lens: Vec<(ClipboardFormat, usize)> = self
            .inline_payloads
            .iter()
            .map(|(fmt, data)| (*fmt, data.len()))
            .collect();
        f.debug_struct("OutboundOsOffer")
            .field("offer_id", &self.offer_id)
            .field("formats", &self.formats)
            .field("secret", &self.secret)
            .field("inline_lens", &inline_lens)
            .finish()
    }
}

/// Failure when reading the current local OS clipboard selection.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReadSelectionError {
    #[error("clipboard item exceeds max_bytes ({max_bytes} bytes; size {size} bytes)")]
    TooLarge {
        format: Option<ClipboardFormat>,
        size: u64,
        max_bytes: u64,
    },
    #[error("clipboard format normalization failed: {0}")]
    Format(#[from] FormatError),
    #[error("clipboard backend read error: {0}")]
    Io(String),
}

impl ReadSelectionError {
    /// Returns `(format, size, max_bytes)` if this error represents an item
    /// exceeding `max_bytes` (either raw or decoded).
    #[must_use]
    pub const fn too_large_details(&self) -> Option<(Option<ClipboardFormat>, u64, u64)> {
        match self {
            Self::TooLarge {
                format,
                size,
                max_bytes,
            } => Some((*format, *size, *max_bytes)),
            Self::Format(FormatError::TooLarge { size, max_bytes }) => {
                Some((None, *size, *max_bytes))
            }
            Self::Format(FormatError::DecodedTooLarge {
                decoded_bytes,
                max_bytes,
            }) => Some((Some(ClipboardFormat::ImagePng), *decoded_bytes, *max_bytes)),
            _ => None,
        }
    }
}

/// Typed failure when fulfilling a lazy clipboard format request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FetchFailure {
    #[error("clipboard offer sequence number is stale")]
    StaleSeq,
    #[error("requested clipboard content is no longer available")]
    Gone,
    #[error("requested clipboard item exceeds max_bytes")]
    TooLarge,
    #[error("source peer is offline")]
    PeerOffline,
    #[error("clipboard module is not running on source peer")]
    PeerModuleAbsent,
    #[error("disconnected from omniput-core")]
    Disconnected,
    #[error("timed out fetching clipboard data from source peer")]
    TimedOut,
    #[error("clipboard fetch protocol error: {0}")]
    ProtocolError(String),
}

impl FetchFailure {
    /// Machine-readable reason code emitted in IPC-visible notices.
    #[must_use]
    pub const fn as_code(&self) -> &'static str {
        match self {
            Self::StaleSeq => "stale_seq",
            Self::Gone => "gone",
            Self::TooLarge => "too_large",
            Self::PeerOffline => "peer_offline",
            Self::PeerModuleAbsent => "peer_module_absent",
            Self::Disconnected => "disconnected",
            Self::TimedOut => "timed_out",
            Self::ProtocolError(_) => "protocol_error",
        }
    }
}

/// Events emitted asynchronously by a [`ClipboardBackend`] to the engine.
pub enum BackendEvent {
    /// External local application changed the clipboard (echoes are suppressed).
    LocalSelectionChanged,
    /// External local application cleared the clipboard (echoes are suppressed).
    LocalSelectionCleared,
    /// Local OS requested bytes for a non-inlined format from `offer_id`.
    FetchFormat {
        offer_id: u64,
        format: ClipboardFormat,
        reply: mpsc::Sender<Result<Vec<u8>, FetchFailure>>,
    },
    /// Unrecoverable backend failure (for example Wayland compositor exited).
    FatalError(String),
}

impl fmt::Debug for BackendEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalSelectionChanged => write!(f, "LocalSelectionChanged"),
            Self::LocalSelectionCleared => write!(f, "LocalSelectionCleared"),
            Self::FetchFormat {
                offer_id, format, ..
            } => f
                .debug_struct("FetchFormat")
                .field("offer_id", offer_id)
                .field("format", format)
                .finish(),
            Self::FatalError(err) => f.debug_tuple("FatalError").field(err).finish(),
        }
    }
}

/// Platform clipboard abstraction implemented by Linux (Wayland), Windows (P9c),
/// and [`FakeClipboardBackend`] for tests.
pub trait ClipboardBackend {
    /// Reads and normalizes the current local clipboard selection bounded by `max_bytes`.
    fn read_local_selection(
        &mut self,
        max_bytes: u64,
    ) -> Result<Option<LocalClipboardData>, ReadSelectionError>;

    /// Sets the local clipboard to advertise `offer` without triggering echo events.
    fn set_remote_offer(&mut self, offer: OutboundOsOffer) -> Result<(), String>;

    /// Clears a previously placed remote clipboard offer without triggering echo events.
    fn clear_remote_offer(&mut self) -> Result<(), String>;
}

/// Who currently owns the fake clipboard contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeClipboardOwner {
    None,
    LocalApp,
    Module,
}

/// Unnormalized local item stored in [`FakeClipboardBackend`] prior to reading.
#[derive(Clone)]
pub enum FakeLocalEntry {
    Normalized(LocalClipboardData),
    RawImage {
        bytes: Vec<u8>,
        mime_hint: Option<String>,
        secret: bool,
    },
    Oversized {
        format: Option<ClipboardFormat>,
        size: u64,
    },
}

struct FakeState {
    owner: FakeClipboardOwner,
    local_entry: Option<FakeLocalEntry>,
    remote_offer: Option<OutboundOsOffer>,
    set_remote_calls: usize,
    clear_remote_calls: usize,
    read_local_calls: usize,
}

/// Thread-safe handle for driving and inspecting a [`FakeClipboardBackend`] in tests.
#[derive(Clone)]
pub struct FakeClipboardHandle {
    state: Arc<Mutex<FakeState>>,
    events_tx: mpsc::Sender<BackendEvent>,
}

/// In-memory fake [`ClipboardBackend`] for OS-independent unit and E2E tests.
pub struct FakeClipboardBackend {
    state: Arc<Mutex<FakeState>>,
}

impl FakeClipboardBackend {
    /// Creates a new fake backend paired with its test controller handle and event receiver.
    #[must_use]
    pub fn new() -> (Self, FakeClipboardHandle, mpsc::Receiver<BackendEvent>) {
        let (events_tx, events_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(FakeState {
            owner: FakeClipboardOwner::None,
            local_entry: None,
            remote_offer: None,
            set_remote_calls: 0,
            clear_remote_calls: 0,
            read_local_calls: 0,
        }));
        (
            Self {
                state: Arc::clone(&state),
            },
            FakeClipboardHandle { state, events_tx },
            events_rx,
        )
    }
}

impl ClipboardBackend for FakeClipboardBackend {
    fn read_local_selection(
        &mut self,
        max_bytes: u64,
    ) -> Result<Option<LocalClipboardData>, ReadSelectionError> {
        let mut g = self.state.lock().unwrap();
        g.read_local_calls += 1;
        if g.owner != FakeClipboardOwner::LocalApp {
            return Ok(None);
        }
        let Some(entry) = g.local_entry.clone() else {
            return Ok(None);
        };
        match entry {
            FakeLocalEntry::Normalized(data) => {
                let mut out = BTreeMap::new();
                for (fmt, bytes) in data.formats {
                    let norm = match fmt {
                        ClipboardFormat::Text => normalize_text(&bytes, max_bytes)?,
                        ClipboardFormat::Html => normalize_html(&bytes, max_bytes)?,
                        ClipboardFormat::ImagePng => validate_png_bytes(&bytes, max_bytes)?,
                    };
                    out.insert(fmt, norm);
                }
                Ok(Some(LocalClipboardData {
                    formats: out,
                    secret: data.secret,
                }))
            }
            FakeLocalEntry::RawImage {
                bytes,
                mime_hint,
                secret,
            } => {
                let png = normalize_image_to_png(&bytes, mime_hint.as_deref(), max_bytes)?;
                let mut formats = BTreeMap::new();
                formats.insert(ClipboardFormat::ImagePng, png);
                Ok(Some(LocalClipboardData { formats, secret }))
            }
            FakeLocalEntry::Oversized { format, size } => Err(ReadSelectionError::TooLarge {
                format,
                size,
                max_bytes,
            }),
        }
    }

    fn set_remote_offer(&mut self, offer: OutboundOsOffer) -> Result<(), String> {
        let mut g = self.state.lock().unwrap();
        g.set_remote_calls += 1;
        g.owner = FakeClipboardOwner::Module;
        g.local_entry = None;
        g.remote_offer = Some(offer);
        // Intentionally does NOT emit LocalSelectionChanged (no echo).
        Ok(())
    }

    fn clear_remote_offer(&mut self) -> Result<(), String> {
        let mut g = self.state.lock().unwrap();
        g.clear_remote_calls += 1;
        if g.owner == FakeClipboardOwner::Module {
            g.owner = FakeClipboardOwner::None;
            g.remote_offer = None;
        }
        // Intentionally does NOT emit LocalSelectionCleared (no echo).
        Ok(())
    }
}

impl FakeClipboardHandle {
    /// Simulates a local application copying plain UTF-8 text.
    pub fn set_local_text(&self, text: &str) {
        let mut formats = BTreeMap::new();
        formats.insert(ClipboardFormat::Text, text.as_bytes().to_vec());
        self.set_local_data(LocalClipboardData {
            formats,
            secret: false,
        });
    }

    /// Simulates a local password manager copying secret UTF-8 text.
    pub fn set_local_secret_text(&self, text: &str) {
        let mut formats = BTreeMap::new();
        formats.insert(ClipboardFormat::Text, text.as_bytes().to_vec());
        self.set_local_data(LocalClipboardData {
            formats,
            secret: true,
        });
    }

    /// Simulates a local application copying arbitrary normalized formats.
    pub fn set_local_data(&self, data: LocalClipboardData) {
        {
            let mut g = self.state.lock().unwrap();
            g.owner = FakeClipboardOwner::LocalApp;
            g.remote_offer = None;
            g.local_entry = Some(FakeLocalEntry::Normalized(data));
        }
        let _ = self.events_tx.send(BackendEvent::LocalSelectionChanged);
    }

    /// Simulates a local application copying a non-PNG image (normalized to PNG on read).
    pub fn set_local_raw_image(&self, bytes: Vec<u8>, mime_hint: Option<&str>, secret: bool) {
        {
            let mut g = self.state.lock().unwrap();
            g.owner = FakeClipboardOwner::LocalApp;
            g.remote_offer = None;
            g.local_entry = Some(FakeLocalEntry::RawImage {
                bytes,
                mime_hint: mime_hint.map(str::to_string),
                secret,
            });
        }
        let _ = self.events_tx.send(BackendEvent::LocalSelectionChanged);
    }

    /// Simulates a local application holding an item larger than `max_bytes`.
    pub fn set_local_oversized(&self, format: Option<ClipboardFormat>, size: u64) {
        {
            let mut g = self.state.lock().unwrap();
            g.owner = FakeClipboardOwner::LocalApp;
            g.remote_offer = None;
            g.local_entry = Some(FakeLocalEntry::Oversized { format, size });
        }
        let _ = self.events_tx.send(BackendEvent::LocalSelectionChanged);
    }

    /// Simulates a local application or password manager clearing the clipboard.
    pub fn clear_local(&self) {
        {
            let mut g = self.state.lock().unwrap();
            g.owner = FakeClipboardOwner::None;
            g.local_entry = None;
            g.remote_offer = None;
        }
        let _ = self.events_tx.send(BackendEvent::LocalSelectionCleared);
    }

    /// Returns the current clipboard owner.
    #[must_use]
    pub fn owner(&self) -> FakeClipboardOwner {
        self.state.lock().unwrap().owner
    }

    /// Returns the currently installed remote offer, if any.
    #[must_use]
    pub fn current_remote_offer(&self) -> Option<OutboundOsOffer> {
        self.state.lock().unwrap().remote_offer.clone()
    }

    /// Returns whether the clipboard currently holds a secret offer or local secret entry.
    #[must_use]
    pub fn is_secret(&self) -> bool {
        let g = self.state.lock().unwrap();
        if let Some(offer) = &g.remote_offer {
            return offer.secret;
        }
        matches!(&g.local_entry, Some(FakeLocalEntry::Normalized(d)) if d.secret)
    }

    /// Returns how many times `set_remote_offer` was called.
    #[must_use]
    pub fn set_remote_calls(&self) -> usize {
        self.state.lock().unwrap().set_remote_calls
    }

    /// Returns how many times `clear_remote_offer` was called.
    #[must_use]
    pub fn clear_remote_calls(&self) -> usize {
        self.state.lock().unwrap().clear_remote_calls
    }

    /// Returns how many times `read_local_selection` was called.
    #[must_use]
    pub fn read_local_calls(&self) -> usize {
        self.state.lock().unwrap().read_local_calls
    }

    /// Simulates a local application pasting `format` from the current clipboard.
    ///
    /// Inline payloads resolve immediately; non-inlined formats trigger a lazy
    /// [`BackendEvent::FetchFormat`] request to the engine.
    pub fn paste(
        &self,
        format: ClipboardFormat,
        timeout: Duration,
    ) -> Result<Vec<u8>, FetchFailure> {
        let (offer_id, inline_opt, has_format) = {
            let g = self.state.lock().unwrap();
            if let Some(offer) = &g.remote_offer {
                (
                    Some(offer.offer_id),
                    offer.inline_payloads.get(&format).cloned(),
                    offer.formats.iter().any(|(f, _)| *f == format),
                )
            } else if let Some(FakeLocalEntry::Normalized(data)) = &g.local_entry {
                return data.formats.get(&format).cloned().ok_or(FetchFailure::Gone);
            } else {
                return Err(FetchFailure::Gone);
            }
        };

        if let Some(bytes) = inline_opt {
            return Ok(bytes);
        }
        if !has_format {
            return Err(FetchFailure::Gone);
        }
        let offer_id = offer_id.ok_or(FetchFailure::Gone)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.events_tx
            .send(BackendEvent::FetchFormat {
                offer_id,
                format,
                reply: reply_tx,
            })
            .map_err(|_| FetchFailure::Disconnected)?;
        reply_rx.recv_timeout(timeout).map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => FetchFailure::TimedOut,
            mpsc::RecvTimeoutError::Disconnected => FetchFailure::Disconnected,
        })?
    }
}
