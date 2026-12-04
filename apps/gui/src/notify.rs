//! Cross-platform desktop notification dispatch.

#[cfg(target_os = "linux")]
use crate::gui_warn;
use crate::state::GuiNotification;
use crate::tray::TrayHandle;

pub fn dispatch(notification: &GuiNotification, tray: &TrayHandle) {
    #[cfg(target_os = "linux")]
    {
        let _ = tray;
        send_linux(notification);
    }

    #[cfg(target_os = "windows")]
    {
        tray.show_balloon(&notification.title, &notification.body, notification.urgent);
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (notification, tray);
    }
}

#[cfg(target_os = "linux")]
fn send_linux(notification: &GuiNotification) {
    use notify_rust::{Notification, Urgency};

    let mut req = Notification::new();
    req.appname("omniput")
        .summary(&notification.title)
        .body(&notification.body);

    if notification.urgent {
        req.urgency(Urgency::Critical);
    }

    if let Err(err) = req.show() {
        gui_warn!("desktop notification failed: {err}");
    }
}
