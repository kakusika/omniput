//! Error types for `omniput-backend-wayland`.

use thiserror::Error;
use wayland_client::ConnectError;
use wayland_client::DispatchError;
use wayland_client::backend::WaylandError as ClientWaylandError;

/// Errors returned by [`crate::WaylandCaptureBackend`] and
/// [`crate::WaylandEmitBackend`].
#[derive(Debug, Error)]
pub enum WaylandError {
    /// Failed to connect to the Wayland display socket.
    #[error("failed to connect to Wayland display: {0}")]
    Connect(#[from] ConnectError),

    /// Underlying Wayland protocol or socket I/O error.
    #[error("Wayland connection error: {0}")]
    Protocol(#[from] ClientWaylandError),

    /// Error while dispatching events on the Wayland `EventQueue`.
    #[error("Wayland event dispatch error: {0}")]
    Dispatch(#[from] DispatchError),

    /// Required Wayland global interface was not advertised by the compositor.
    #[error("compositor does not advertise required global `{0}`")]
    MissingGlobal(&'static str),

    /// Required `wl_seat` capability (pointer or keyboard) is unavailable.
    #[error("seat does not provide required capability `{0}`")]
    MissingCapability(&'static str),

    /// Layer-shell grab surface was closed unexpectedly by the compositor.
    #[error("grab layer surface was closed by the compositor")]
    GrabSurfaceClosed,

    /// Failed to read, create, or compile an XKB keymap.
    #[error("XKB keymap error: {0}")]
    Keymap(String),

    /// Operating system I/O error (polling, memfd, or reading keymap fd).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
