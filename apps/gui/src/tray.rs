//! System tray abstraction across Linux (StatusNotifierItem) and Windows.

use crate::ipc::CommandSender;
use crate::state::GuiState;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows;

#[cfg(target_os = "windows")]
pub(crate) use windows::{WINDOW_CLASS_NAME, WM_APP_SHOW_WINDOW};

#[derive(Clone)]
pub struct TrayHandle {
    #[cfg(target_os = "linux")]
    inner: linux::LinuxTrayHandle,
    #[cfg(target_os = "windows")]
    inner: windows::WindowsTrayHandle,
}

impl TrayHandle {
    pub fn update(&self, state: &GuiState) {
        #[cfg(target_os = "linux")]
        self.inner.update(state);

        #[cfg(target_os = "windows")]
        self.inner.update(state);

        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = state;
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn show_balloon(&self, title: &str, body: &str, urgent: bool) {
        #[cfg(target_os = "windows")]
        self.inner.show_balloon(title, body, urgent);

        #[cfg(not(target_os = "windows"))]
        let _ = (title, body, urgent);
    }

    pub fn shutdown(&self) {
        #[cfg(target_os = "linux")]
        self.inner.shutdown();

        #[cfg(target_os = "windows")]
        self.inner.shutdown();
    }
}

pub fn spawn_tray(cmd_tx: CommandSender, on_action: Box<dyn Fn() + Send + Sync>) -> TrayHandle {
    #[cfg(target_os = "linux")]
    {
        TrayHandle {
            inner: linux::spawn(cmd_tx, on_action),
        }
    }

    #[cfg(target_os = "windows")]
    {
        TrayHandle {
            inner: windows::spawn(cmd_tx, on_action),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (cmd_tx, on_action);
        TrayHandle {}
    }
}
