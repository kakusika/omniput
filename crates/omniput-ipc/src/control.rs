//! Lightweight local control channel and per-user state path helpers shared
//! by external modules (`overlay`, `ref`, `drop`) and `omniput-gui`.
//!
//! - On Unix (Linux): user-restricted (`0o600`) Unix domain sockets under
//!   `$XDG_RUNTIME_DIR` (falling back to `/tmp/<name>-<uid>.sock`).
//! - On Windows: hidden message window receiving `WM_COPYDATA` payloads.

use std::env;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

pub const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_millis(500);
pub const DEFAULT_CONTROL_TIMEOUT_MS: u32 = 500;
pub const MAX_CONTROL_PAYLOAD_BYTES: usize = 4096;

/// Resolves the per-user local state file path for `file_name` (such as
/// `"overlay-state.ctmt"` or `"ref-state.ctmt"`):
/// - Windows: `%LOCALAPPDATA%\omniput\<file_name>`
/// - Unix: `$XDG_STATE_HOME/omniput/<file_name>` (falling back to
///   `$HOME/.local/state/omniput/<file_name>`).
pub fn user_state_file_path(file_name: &str) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let local = env::var_os("LOCALAPPDATA")?;
        if local.is_empty() {
            return None;
        }
        Some(PathBuf::from(local).join("omniput").join(file_name))
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(state_home) = env::var_os("XDG_STATE_HOME")
            && !state_home.is_empty()
        {
            return Some(PathBuf::from(state_home).join("omniput").join(file_name));
        }
        let home = env::var_os("HOME")?;
        if home.is_empty() {
            return None;
        }
        Some(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("omniput")
                .join(file_name),
        )
    }
}

/// Spawns a sibling binary `bin_base` (appending `.exe` on Windows) next to
/// the current executable, falling back to `PATH` lookup if not co-located.
pub fn spawn_sibling_binary(bin_base: &str) -> io::Result<()> {
    let bin_name = if cfg!(target_os = "windows") {
        format!("{bin_base}.exe")
    } else {
        bin_base.to_string()
    };
    let bin = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&bin_name)))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(bin_name));

    Command::new(bin).spawn().map(|_| ())
}

/// Sends a single control command to a running module using the platform's
/// local control channel (Unix domain socket on Unix, `WM_COPYDATA` on Windows).
pub fn send_control_command(
    socket_file_name: &str,
    win_class: &str,
    win_magic: usize,
    command: &str,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        let _ = (win_class, win_magic);
        let path = runtime_socket_path(socket_file_name);
        send_unix_command(&path, command, DEFAULT_CONTROL_TIMEOUT)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = socket_file_name;
        send_copydata_command(win_class, win_magic, command, DEFAULT_CONTROL_TIMEOUT_MS)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (socket_file_name, win_class, win_magic, command);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "local module control is only supported on Unix and Windows",
        ))
    }
}

/// Sends `command` to a running module, auto-launching `bin_base` and retrying
/// briefly if no running instance answers yet.
pub fn dispatch_or_launch(
    bin_base: &str,
    socket_file_name: &str,
    win_class: &str,
    win_magic: usize,
    command: &str,
) -> io::Result<()> {
    if send_control_command(socket_file_name, win_class, win_magic, command).is_ok() {
        return Ok(());
    }
    spawn_sibling_binary(bin_base)?;
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(60));
        if send_control_command(socket_file_name, win_class, win_magic, command).is_ok() {
            return Ok(());
        }
    }
    send_control_command(socket_file_name, win_class, win_magic, command)
}

#[cfg(unix)]
mod unix_control {
    use std::env;
    use std::fs::{self, Permissions};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::{DEFAULT_CONTROL_TIMEOUT, MAX_CONTROL_PAYLOAD_BYTES};

    /// Resolves a per-user runtime socket path such as `omniput-drop.sock`.
    pub fn runtime_socket_path(socket_file_name: &str) -> PathBuf {
        if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
            && !dir.is_empty()
        {
            return PathBuf::from(dir).join(socket_file_name);
        }
        let uid = rustix::process::getuid().as_raw();
        let stem = socket_file_name
            .strip_suffix(".sock")
            .unwrap_or(socket_file_name);
        PathBuf::from(format!("/tmp/{stem}-{uid}.sock"))
    }

    /// Sends a single newline-terminated control command over a Unix socket.
    pub fn send_unix_command(path: &Path, command: &str, timeout: Duration) -> io::Result<()> {
        let mut stream = UnixStream::connect(path)?;
        let _ = stream.set_write_timeout(Some(timeout));
        stream.write_all(command.as_bytes())?;
        stream.write_all(b"\n")?;
        stream.flush()
    }

    /// Non-blocking Unix domain socket server for single-instance module control.
    pub struct UnixControlServer {
        path: PathBuf,
        listener: UnixListener,
    }

    impl UnixControlServer {
        /// Binds `path` with `0o600` permissions, removing a stale socket file
        /// if no live listener responds on it.
        pub fn bind(path: PathBuf, module_label: &str) -> io::Result<Self> {
            if path.exists() {
                if UnixStream::connect(&path).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "another {module_label} instance is already listening on {}",
                            path.display()
                        ),
                    ));
                }
                let _ = fs::remove_file(&path);
            }
            let listener = UnixListener::bind(&path)?;
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            Ok(Self { path, listener })
        }

        pub fn as_fd(&self) -> BorrowedFd<'_> {
            self.listener.as_fd()
        }

        /// Drains all pending client connections and returns non-empty lines.
        pub fn try_accept_lines(&self) -> Vec<String> {
            let mut lines = Vec::new();
            loop {
                match self.listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(DEFAULT_CONTROL_TIMEOUT));
                        let mut buf = [0u8; MAX_CONTROL_PAYLOAD_BYTES];
                        if let Ok(n) = stream.read(&mut buf)
                            && let Ok(text) = std::str::from_utf8(&buf[..n])
                        {
                            for line in text.lines() {
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    lines.push(trimmed.to_string());
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            lines
        }
    }

    impl Drop for UnixControlServer {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
pub use unix_control::{UnixControlServer, runtime_socket_path, send_unix_command};

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win_control {
    use std::ffi::c_void;
    use std::io;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GWLP_USERDATA, GetMessageW,
        GetWindowLongPtrW, MSG, RegisterClassW, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
        SetWindowLongPtrW, TranslateMessage, WM_COPYDATA, WNDCLASSW,
    };

    use super::MAX_CONTROL_PAYLOAD_BYTES;

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Sends a UTF-8 control command to a running module's hidden control window.
    pub fn send_copydata_command(
        window_class: &str,
        magic: usize,
        command: &str,
        timeout_ms: u32,
    ) -> io::Result<()> {
        let class_w = to_wide_null(window_class);
        // SAFETY: `class_w` is NUL-terminated UTF-16.
        let hwnd = unsafe { FindWindowW(class_w.as_ptr(), null()) };
        if hwnd.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no running control window `{window_class}` found"),
            ));
        }
        let bytes = command.as_bytes();
        let cds = COPYDATASTRUCT {
            dwData: magic,
            cbData: bytes.len() as u32,
            lpData: bytes.as_ptr() as *mut c_void,
        };
        let mut result: usize = 0;
        // SAFETY: `cds` and `bytes` remain alive for the duration of `SendMessageTimeoutW`.
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_COPYDATA,
                0,
                (&raw const cds) as LPARAM,
                SMTO_ABORTIFHUNG,
                timeout_ms,
                &raw mut result,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    struct ListenerState {
        magic: usize,
        on_message: Box<dyn Fn(String) + Send + Sync>,
    }

    unsafe extern "system" fn copydata_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_COPYDATA && lparam != 0 {
            // SAFETY: `GWLP_USERDATA` points to a live `ListenerState` owned by the message loop.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ListenerState;
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                let cds = unsafe { &*(lparam as *const COPYDATASTRUCT) };
                let len = cds.cbData as usize;
                if cds.dwData == state.magic
                    && !cds.lpData.is_null()
                    && len > 0
                    && len <= MAX_CONTROL_PAYLOAD_BYTES
                {
                    let bytes =
                        unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, len) };
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        (state.on_message)(text.to_string());
                    }
                    return 1;
                }
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Spawns a background Win32 message-loop thread hosting a hidden
    /// `WM_COPYDATA` control window registered under `window_class`.
    pub fn spawn_copydata_listener<F>(
        thread_name: &str,
        window_class: &'static str,
        magic: usize,
        on_message: F,
    ) where
        F: Fn(String) + Send + Sync + 'static,
    {
        let _ = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || unsafe {
                let hinstance = GetModuleHandleW(null());
                let class_w = to_wide_null(window_class);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(copydata_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_w.as_ptr(),
                    ..std::mem::zeroed()
                };
                RegisterClassW(&raw const wc);
                let hwnd = CreateWindowExW(
                    0,
                    class_w.as_ptr(),
                    class_w.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    hinstance,
                    null(),
                );
                if hwnd.is_null() {
                    return;
                }
                let state = Box::into_raw(Box::new(ListenerState {
                    magic,
                    on_message: Box::new(on_message),
                }));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state));
            });
    }
}

#[cfg(target_os = "windows")]
pub use win_control::{send_copydata_command, spawn_copydata_listener};

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn unix_control_server_receives_commands_and_cleans_up_socket() {
        let path = std::env::temp_dir().join(format!(
            "omniput-ipc-control-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let server = UnixControlServer::bind(path.clone(), "test-module").unwrap();
        send_unix_command(&path, "open\nping", DEFAULT_CONTROL_TIMEOUT).unwrap();
        let lines = server.try_accept_lines();
        assert_eq!(lines, vec!["open".to_string(), "ping".to_string()]);
        drop(server);
        assert!(!path.exists());
    }

    #[test]
    fn user_state_file_path_ends_with_omniput_and_file_name() {
        if let Some(path) = user_state_file_path("overlay-state.ctmt") {
            assert_eq!(
                path.file_name().and_then(|s| s.to_str()),
                Some("overlay-state.ctmt")
            );
            assert_eq!(
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str()),
                Some("omniput")
            );
        }
    }
}
