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

    /// The dedicated Win32 message-loop thread exited unexpectedly without a
    /// recorded reason.
    #[error("Windows capture message-loop thread exited unexpectedly")]
    ThreadExited,

    /// The dedicated Win32 message-loop exited due to a Win32 API error.
    #[error("Windows capture message-loop failed in `{api}`: {source}")]
    MessageLoopFailed {
        api: &'static str,
        #[source]
        source: std::io::Error,
    },

    /// The dedicated Win32 message-loop exited unexpectedly with a specific reason
    /// (for example an unrequested `WM_QUIT` or `WM_DESTROY`).
    #[error("Windows capture message-loop thread exited unexpectedly: {reason}")]
    UnexpectedMessageLoopExit { reason: String },

    /// A dedicated Windows backend thread panicked.
    #[error("Windows `{thread}` thread panicked: {detail}")]
    ThreadPanicked {
        thread: &'static str,
        detail: String,
    },

    /// A synchronous command posted to the Windows capture thread timed out.
    #[error("Windows capture thread did not acknowledge `{command}` within {timeout_ms} ms")]
    CommandTimeout {
        command: &'static str,
        timeout_ms: u64,
    },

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
            Self::ThreadSpawn(_)
            | Self::ThreadExited
            | Self::MessageLoopFailed { .. }
            | Self::UnexpectedMessageLoopExit { .. }
            | Self::ThreadPanicked { .. }
            | Self::CommandTimeout { .. }
            | Self::HookReinstallFailed { .. } => ErrorClass::Fatal,
            Self::HookLost | Self::SendInputBlocked { .. } | Self::DesktopUnavailable => {
                ErrorClass::Transient
            }
            Self::Win32 { api, .. } => match *api {
                "WaitForSingleObject"
                | "PostMessageW"
                | "GetMessageW"
                | "GetMessageW(env)"
                | "SetTimer(REINSTALL_TIMER_ID)"
                | "WaitForMultipleObjects(dir_watcher)"
                | "RegisterClassExW"
                | "CreateWindowExW"
                | "SetLayeredWindowAttributes"
                | "RegisterRawInputDevices" => ErrorClass::Fatal,
                _ => ErrorClass::Transient,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_error_classification_and_messages_preserve_cause() {
        let msg_err = WindowsError::MessageLoopFailed {
            api: "GetMessageW",
            source: std::io::Error::from_raw_os_error(6),
        };
        assert_eq!(msg_err.classify(), ErrorClass::Fatal);
        assert!(msg_err.to_string().contains("GetMessageW"));

        let quit_err = WindowsError::UnexpectedMessageLoopExit {
            reason: "unexpected WM_QUIT (wParam=0)".to_string(),
        };
        assert_eq!(quit_err.classify(), ErrorClass::Fatal);
        assert!(quit_err.to_string().contains("WM_QUIT"));

        let panic_err = WindowsError::ThreadPanicked {
            thread: "omniput-win-capture",
            detail: "boom".to_string(),
        };
        assert_eq!(panic_err.classify(), ErrorClass::Fatal);
        assert!(panic_err.to_string().contains("omniput-win-capture"));
        assert!(panic_err.to_string().contains("boom"));

        let timeout_err = WindowsError::CommandTimeout {
            command: "WM_APP_GRAB",
            timeout_ms: 2000,
        };
        assert_eq!(timeout_err.classify(), ErrorClass::Fatal);
        assert!(timeout_err.to_string().contains("WM_APP_GRAB"));

        let fg_win_err = WindowsError::Win32 {
            api: "GetMessageW(fg)",
            source: std::io::Error::from_raw_os_error(5),
        };
        assert_eq!(
            fg_win_err.classify(),
            ErrorClass::Transient,
            "foreground monitor errors are optional and must never kill capture"
        );
        assert_eq!(
            WindowsError::DesktopUnavailable.classify(),
            ErrorClass::Transient
        );
        assert_eq!(WindowsError::HookLost.classify(), ErrorClass::Transient);
    }
}
