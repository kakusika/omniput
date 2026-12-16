//! Local control client for `omniput-drop`, auto-launching the daemon if needed.

use std::env;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::state::DropAction;

fn spawn_drop_daemon() -> io::Result<()> {
    let bin_name = if cfg!(target_os = "windows") {
        "omniput-drop.exe"
    } else {
        "omniput-drop"
    };
    let bin = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(bin_name));

    Command::new(bin).spawn().map(|_| ())
}

pub fn dispatch_drop_action(action: DropAction) -> io::Result<()> {
    let cmd = match action {
        DropAction::OpenZone => "open",
        DropAction::PickAndSend => "pick-send",
    };

    if send_drop_command(cmd).is_ok() {
        return Ok(());
    }

    spawn_drop_daemon()?;
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(60));
        if send_drop_command(cmd).is_ok() {
            return Ok(());
        }
    }
    send_drop_command(cmd)
}

#[cfg(target_os = "linux")]
fn drop_socket_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("omniput-drop.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/omniput-drop-{uid}.sock"))
}

#[cfg(target_os = "linux")]
pub fn send_drop_command(command: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let path = drop_socket_path();
    let mut stream = UnixStream::connect(&path)?;
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn send_drop_command(command: &str) -> io::Result<()> {
    use std::ffi::c_void;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::LPARAM;
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA,
    };

    const CONTROL_WINDOW_CLASS_NAME: &str = "OmniputDropControlWindow";
    const COPYDATA_DROP_CMD: usize = 0x4F50_4452; // "OPDR"
    const SEND_TIMEOUT_MS: u32 = 500;

    let class_w: Vec<u16> = CONTROL_WINDOW_CLASS_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `class_w` is NUL-terminated UTF-16.
    let hwnd = unsafe { FindWindowW(class_w.as_ptr(), null()) };
    if hwnd.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "omniput-drop is not running",
        ));
    }
    let bytes = command.as_bytes();
    let cds = COPYDATASTRUCT {
        dwData: COPYDATA_DROP_CMD,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr() as *mut c_void,
    };
    let mut result: usize = 0;
    // SAFETY: `cds` and `bytes` remain alive for `SendMessageTimeoutW`.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            0,
            (&raw const cds) as LPARAM,
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            &raw mut result,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn send_drop_command(_command: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "omniput-drop control is only supported on Linux and Windows",
    ))
}
