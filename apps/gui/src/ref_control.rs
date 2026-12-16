//! Local reference-board state reader and control client for `omniput-ref`.
//!
//! Reads `ref-state.ctmt` to keep the system tray's `Ref Board` submenu in sync
//! and sends commands directly to `omniput-ref` over its per-user local control
//! channel (auto-launching `omniput-ref` if it is not running yet).

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::state::{RefBoardAction, RefBoardSummary};

const STATE_FILE_NAME: &str = "ref-state.ctmt";

#[derive(Debug, Default, Deserialize)]
struct PinEntryStub {}

#[derive(Debug, Default, Deserialize)]
struct RefStateRaw {
    #[serde(default)]
    all_hidden: bool,
    #[serde(default)]
    pins: Vec<PinEntryStub>,
}

/// Resolves the default per-user path for `ref-state.ctmt`.
pub fn default_ref_state_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let local = env::var_os("LOCALAPPDATA")?;
        if local.is_empty() {
            return None;
        }
        Some(PathBuf::from(local).join("omniput").join(STATE_FILE_NAME))
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(state_home) = env::var_os("XDG_STATE_HOME")
            && !state_home.is_empty()
        {
            return Some(
                PathBuf::from(state_home)
                    .join("omniput")
                    .join(STATE_FILE_NAME),
            );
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
                .join(STATE_FILE_NAME),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefStateStamp {
    len: u64,
    modified: Option<SystemTime>,
}

pub fn current_ref_state_stamp() -> Option<RefStateStamp> {
    let path = default_ref_state_path()?;
    let meta = fs::metadata(path).ok()?;
    Some(RefStateStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

pub fn load_ref_board_summary_from(path: &Path) -> RefBoardSummary {
    let Ok(raw) = fs::read_to_string(path) else {
        return RefBoardSummary::default();
    };
    let Ok(parsed) = cotomet::parse_file(&raw) else {
        return RefBoardSummary::default();
    };
    let Ok(st) = cotomet::from_value::<RefStateRaw>(parsed.body) else {
        return RefBoardSummary::default();
    };
    RefBoardSummary {
        pin_count: st.pins.len(),
        all_hidden: st.all_hidden,
    }
}

pub fn load_default_ref_board_summary() -> RefBoardSummary {
    default_ref_state_path()
        .map(|p| load_ref_board_summary_from(&p))
        .unwrap_or_default()
}

fn spawn_ref_daemon() -> io::Result<()> {
    let bin_name = if cfg!(target_os = "windows") {
        "omniput-ref.exe"
    } else {
        "omniput-ref"
    };
    let bin = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(bin_name));

    Command::new(bin).spawn().map(|_| ())
}

/// Dispatches a tray `RefBoardAction` to `omniput-ref`, auto-launching it if needed.
pub fn dispatch_ref_action(action: RefBoardAction) -> io::Result<()> {
    let cmd = match action {
        RefBoardAction::PinClipboard => "pin-clipboard",
        RefBoardAction::PickFiles => "pick-files",
        RefBoardAction::PickFolder => "pick-folder",
        RefBoardAction::ToggleAll => "toggle-all",
        RefBoardAction::Clear => "clear",
    };

    if send_ref_command(cmd).is_ok() {
        return Ok(());
    }

    // Auto-start `omniput-ref` when the user invokes a Ref Board action.
    spawn_ref_daemon()?;
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(50));
        if send_ref_command(cmd).is_ok() {
            return Ok(());
        }
    }
    send_ref_command(cmd)
}

#[cfg(target_os = "linux")]
fn ref_socket_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("omniput-ref.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/omniput-ref-{uid}.sock"))
}

#[cfg(target_os = "linux")]
pub fn send_ref_command(command: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let path = ref_socket_path();
    let mut stream = UnixStream::connect(&path)?;
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn send_ref_command(command: &str) -> io::Result<()> {
    use std::ffi::c_void;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::LPARAM;
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA,
    };

    const CONTROL_WINDOW_CLASS_NAME: &str = "OmniputRefControlWindow";
    const COPYDATA_REF_CMD: usize = 0x4F50_5246; // "OPRF"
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
            "omniput-ref is not running",
        ));
    }
    let bytes = command.as_bytes();
    let cds = COPYDATASTRUCT {
        dwData: COPYDATA_REF_CMD,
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
pub fn send_ref_command(_command: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "omniput-ref control is only supported on Linux and Windows",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn load_ref_board_summary_reads_pin_count_and_visibility() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "omniput-gui-ref-state-{}-{stamp}",
            std::process::id()
        ));
        let path = dir.join(STATE_FILE_NAME);
        assert_eq!(load_ref_board_summary_from(&path), RefBoardSummary::default());

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            "all_hidden: true\npins: (\n  (id: \"a\")\n  (id: \"b\")\n)\n",
        )
        .unwrap();
        assert_eq!(
            load_ref_board_summary_from(&path),
            RefBoardSummary {
                pin_count: 2,
                all_hidden: true,
            }
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
