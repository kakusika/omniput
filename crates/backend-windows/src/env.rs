//! Dedicated Windows pointer-environment and screen-layout reader isolated
//! onto its own background thread outside the input hot path.
//!
//! Notification strategy:
//! - Creates a hidden top-level `WS_POPUP` window (`sys::EnvWindow`) on the
//!   reader thread (not `HWND_MESSAGE`, which does not receive `HWND_BROADCAST`
//!   notifications) so Windows delivers `WM_SETTINGCHANGE` and
//!   `WM_DISPLAYCHANGE` immediately when pointer speed, "Enhance pointer
//!   precision", or monitor geometry/DPI change.
//! - Arms a 30 s `SetTimer` fallback on that same window so registry/driver
//!   adjustments that omit `SPIF_SENDCHANGE` are still picked up without
//!   ever touching the capture or emit threads.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use omniput_backend::{
    EnvironmentReaderWaker, OsPointerSettings, PointerEnvironment, PointerEnvironmentReader,
    ScreenOutput,
};

use crate::error::WindowsError;
use crate::sys::{self, EnvWindow, WM_APP_ENV_QUIT, WindowHandle};

/// Thread-safe waker for [`WindowsPointerEnvironmentReader`].
#[derive(Clone)]
pub struct WindowsEnvWaker {
    hwnd: WindowHandle,
    stopped: Arc<AtomicBool>,
}

impl EnvironmentReaderWaker for WindowsEnvWaker {
    fn wake(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.hwnd.post_command(WM_APP_ENV_QUIT);
    }
}

/// Synchronous Windows [`PointerEnvironmentReader`] driven by `WM_SETTINGCHANGE`,
/// `WM_DISPLAYCHANGE`, and a reader-local fallback `WM_TIMER`.
pub struct WindowsPointerEnvironmentReader {
    window: EnvWindow,
    stopped: Arc<AtomicBool>,
}

impl WindowsPointerEnvironmentReader {
    /// Creates the thread-affine notification window on the calling reader
    /// thread and enables per-monitor DPI v2 awareness for physical monitor
    /// bounds.
    pub fn connect() -> Result<Self, WindowsError> {
        let window = EnvWindow::create()?;
        Ok(Self {
            window,
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl PointerEnvironmentReader for WindowsPointerEnvironmentReader {
    type Error = WindowsError;
    type Waker = WindowsEnvWaker;

    fn waker(&self) -> Self::Waker {
        WindowsEnvWaker {
            hwnd: self.window.handle(),
            stopped: Arc::clone(&self.stopped),
        }
    }

    fn read_environment(&mut self) -> PointerEnvironment {
        let mut outputs: Vec<ScreenOutput> = Vec::with_capacity(8);
        let _ = sys::enumerate_monitor_outputs(&mut outputs);
        let windows = sys::read_pointer_settings().ok();
        PointerEnvironment {
            settings: OsPointerSettings {
                os: "windows".to_string(),
                windows,
                hyprland: None,
            },
            outputs,
        }
    }

    fn wait_for_change(&mut self) -> Result<ControlFlow<()>, Self::Error> {
        match self.window.wait_for_change(&self.stopped)? {
            true => Ok(ControlFlow::Continue(())),
            false => Ok(ControlFlow::Break(())),
        }
    }
}
