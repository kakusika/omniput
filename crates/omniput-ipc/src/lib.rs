//! `omniput-ipc`: local IPC transport, framing, server, and client for
//! `omniput.ipc.v1`.
//!
//! # Architecture & Design Decisions
//!
//! - **Independent client boundary:** Clients (the `omniput` CLI today, the
//!   Slint GUI and external modules next) depend only on `omniput-ipc` and
//!   `omniput-proto` without pulling in `omniput-core`, input backends, or
//!   networking.
//! - **Framing ([`framing`]):** Length-prefixed `omniput.ipc.v1` protobuf
//!   frames (4-byte big-endian payload length bounded by
//!   [`MAX_IPC_FRAME_BYTES`]).
//! - **Per-user transport security:**
//!   - Unix: domain sockets placed in a `0o700` directory with `0o600` socket
//!     permissions under `$XDG_RUNTIME_DIR/omniput/omniput.sock` (falling back to
//!     `$XDG_STATE_HOME` / local data dir).
//!   - Windows: overlapped named pipes (`\\.\pipe\omniput-ipc-<user>`) created
//!     with `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, and
//!     a DACL granting `FILE_ALL_ACCESS` solely to the current user's token SID.
//! - **Client ergonomics & subscription demultiplexing:**
//!   - [`IpcClient`] provides both typed request methods (e.g.
//!     [`IpcClient::status`], [`IpcClient::go_peer`], [`IpcClient::set_layout`])
//!     and raw [`IpcClient::request`] for forward compatibility.
//!   - [`IpcClient::subscribe`] promotes a connection to an
//!     [`IpcSubscription`] whose background reader demultiplexes daemon
//!     responses and [`omniput_proto::ipc_wire::ipc::IpcEvent`]s onto separate
//!     channels, and can be [`split`](IpcSubscription::split) into a
//!     `Clone + Send + Sync` [`IpcClientWriter`] and an [`IpcEventReceiver`]
//!     so UI threads and event-loop threads never block each other. Dropping all
//!     handles shuts down the reader stream and joins the reader thread cleanly.
//! - **Strict `unsafe` isolation:** Crate-wide `unsafe_code = "deny"` and
//!   `unsafe_op_in_unsafe_fn = "deny"`; on Windows, all Win32 FFI is confined
//!   to the private `sys` module via small safe wrapper functions and RAII
//!   guards.

mod client;
pub mod control;
mod endpoint;
pub mod framing;
mod server;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod sys;
#[cfg(unix)]
mod unix;
#[cfg(target_os = "windows")]
mod win_pipe;

pub use client::{IpcClient, IpcClientWriter, IpcEventReceiver, IpcSubscription};
pub use endpoint::{AmbiguousTargetCandidate, IpcEndpoint, IpcError, default_ipc_endpoint};
pub use framing::{IpcFrameError, MAX_IPC_FRAME_BYTES};
pub use server::{
    ClientHandle, IncomingRequest, IpcServer, MAX_IPC_OUTBOUND_EVENT_BYTES, SendEventStatus,
};
