//! Error types for `omniput-backend-windows`.

use omniput_backend::{BackendError, ErrorClass};
use thiserror::Error;

/// Errors returned by [`crate::WindowsCaptureBackend`] and
/// [`crate::WindowsEmitBackend`].
#[derive(Debug, Error)]
pub enum WindowsError {
    /// A Win32 API call failed.
    #[error("Win32 API `{api}` failed: {source}")]
    Win32 {
        api: &'static str,
        #[source]
        source: std::io::Error,
    },

    /// Failed to spawn the dedicated hook/message-loop thread.
    #[error("failed to spawn Windows capture thread: {0}")]
    ThreadSpawn(#[from] std::io::Error),

    /// The dedicated Win32 message-loop thread exited unexpectedly.
    #[error("Windows capture message-loop thread exited unexpectedly")]
    ThreadExited,

    /// A low-level input hook (`WH_KEYBOARD_LL` or `WH_MOUSE_LL`) was silently
    /// removed by Windows during an active grab (for example due to
    /// `LowLevelHooksTimeout` or a secure desktop switch).
    #[error("low-level input hook was lost during capture")]
    HookLost,

    /// Reinstalling low-level input hooks failed after all backoff retries.
    #[error("failed to reinstall low-level input hooks after {attempts} attempts: {source}")]
    HookReinstallFailed {
        attempts: u32,
        #[source]
        source: std::io::Error,
    },

    /// `SendInput` rejected or injected fewer events than requested, typically
    /// because an elevated (administrator) window has focus (UIPI) or the
    /// secure desktop is active.
    #[error("SendInput blocked or failed ({sent}/{expected} injected): {source}")]
    SendInputBlocked {
        sent: u32,
        expected: u32,
        #[source]
        source: std::io::Error,
    },

    /// The interactive user desktop is currently unavailable because the
    /// workstation is locked, disconnected, or switched to a secure desktop.
    #[error("user input desktop unavailable (locked, disconnected, or secure desktop active)")]
    DesktopUnavailable,
}

impl BackendError for WindowsError {
    fn classify(&self) -> ErrorClass {
        match self {
            Self::ThreadSpawn(_) | Self::ThreadExited | Self::HookReinstallFailed { .. } => {
                ErrorClass::Fatal
            }
            Self::HookLost | Self::SendInputBlocked { .. } | Self::DesktopUnavailable => {
                ErrorClass::Transient
            }
            Self::Win32 { api, .. } => match *api {
                "WaitForSingleObject"
                | "PostMessageW"
                | "GetMessageW"
                | "GetMessageW(env)"
                | "GetMessageW(fg)"
                | "WaitForMultipleObjects(dir_watcher)"
                | "PostThreadMessageW"
                | "RegisterClassExW"
                | "CreateWindowExW"
                | "RegisterRawInputDevices" => ErrorClass::Fatal,
                _ => ErrorClass::Transient,
            },
        }
    }
}
