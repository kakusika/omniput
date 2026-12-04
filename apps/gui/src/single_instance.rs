//! Single-instance guard for `omniput-gui`.
//!
//! If another instance is already running, asks it to show its main window and
//! returns `None` so the second process exits cleanly.

use crate::ipc::CommandSender;

#[cfg(target_os = "linux")]
mod platform {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::thread;

    use crate::gui_warn;
    use crate::ipc::CommandSender;
    use crate::state::GuiCommand;

    pub struct Guard {
        socket_path: PathBuf,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }

    fn gui_socket_path() -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("omniput").join("omniput-gui.sock")
    }

    pub fn acquire(
        cmd_tx: CommandSender,
        on_show: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Guard> {
        let socket_path = gui_socket_path();
        if let Some(parent) = socket_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        if let Ok(mut stream) = UnixStream::connect(&socket_path) {
            let _ = stream.write_all(b"SHOW\n");
            return None;
        }

        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }

        let listener = match UnixListener::bind(&socket_path) {
            Ok(l) => l,
            Err(err) => {
                gui_warn!("single-instance socket bind failed: {err}");
                return Some(Guard { socket_path });
            }
        };

        let _ = thread::Builder::new()
            .name("omniput-gui-instance".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut buf = [0u8; 16];
                    let mut s = stream;
                    if let Ok(n) = s.read(&mut buf)
                        && buf[..n].starts_with(b"SHOW")
                    {
                        let _ = cmd_tx.send(GuiCommand::ShowWindow);
                        on_show();
                    }
                }
            });

        Some(Guard { socket_path })
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

    use crate::ipc::CommandSender;
    use crate::tray::{WINDOW_CLASS_NAME, WM_APP_SHOW_WINDOW};

    pub struct Guard {
        handle: HANDLE,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn acquire(
        _cmd_tx: CommandSender,
        _on_show: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Guard> {
        let name = to_wide_null("Local\\omniput-gui-instance");
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if !handle.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                let class_w = to_wide_null(WINDOW_CLASS_NAME);
                let hwnd = FindWindowW(class_w.as_ptr(), std::ptr::null());
                if !hwnd.is_null() {
                    let _ = PostMessageW(hwnd, WM_APP_SHOW_WINDOW, 0, 0);
                }
                return None;
            }
            Some(Guard { handle })
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod platform {
    use crate::ipc::CommandSender;
    pub struct Guard;
    pub fn acquire(_cmd_tx: CommandSender, _on_show: Box<dyn Fn() + Send + Sync>) -> Option<Guard> {
        Some(Guard)
    }
}

pub use platform::Guard;

pub fn acquire(cmd_tx: CommandSender, on_show: Box<dyn Fn() + Send + Sync>) -> Option<Guard> {
    platform::acquire(cmd_tx, on_show)
}
