//! Windows backend stub for `omniput-tablet`.
//!
//! On Windows, pen drawing and button-to-shortcut-key mapping are handled by the
//! vendor driver (e.g. Wacom Driver) while `omniput-overlay` receives global
//! hotkeys and tracks pen coordinates via `GetPointerInfo`.

use std::sync::mpsc::Receiver;

use omniput_ipc::IpcEndpoint;

use crate::config::ResolvedTabletConfig;

pub fn create_wakeup_notifier() -> Box<dyn Fn() + Send + Sync> {
    Box::new(|| {})
}

pub fn run(rx: Receiver<ResolvedTabletConfig>, _ipc_override: Option<IpcEndpoint>) {
    eprintln!(
        "omniput-tablet: running on Windows (tablet drawing/buttons are delegated to OS/Wacom Driver; keeping module registered)"
    );
    while rx.recv().is_ok() {}
}
