//! Local reference-board state reader and control client for `omniput-ref`.
//!
//! Reads `ref-state.ctmt` to keep the system tray's `Ref Board` submenu in sync
//! and sends commands directly to `omniput-ref` over its per-user local control
//! channel (auto-launching `omniput-ref` if it is not running yet).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use omniput_ipc::control::{dispatch_or_launch, send_control_command, user_state_file_path};
use serde::Deserialize;

use crate::state::{RefBoardAction, RefBoardSummary};

const STATE_FILE_NAME: &str = "ref-state.ctmt";
const REF_BIN: &str = "omniput-ref";
const REF_SOCKET: &str = "omniput-ref.sock";
const REF_WIN_CLASS: &str = "OmniputRefControlWindow";
const REF_WIN_MAGIC: usize = 0x4F50_5246; // "OPRF"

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
    user_state_file_path(STATE_FILE_NAME)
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

/// Dispatches a tray `RefBoardAction` to `omniput-ref`, auto-launching it if needed.
pub fn dispatch_ref_action(action: RefBoardAction) -> io::Result<()> {
    let cmd = match action {
        RefBoardAction::PinClipboard => "pin-clipboard",
        RefBoardAction::PickFiles => "pick-files",
        RefBoardAction::PickFolder => "pick-folder",
        RefBoardAction::ToggleAll => "toggle-all",
        RefBoardAction::Clear => "clear",
    };
    dispatch_or_launch(REF_BIN, REF_SOCKET, REF_WIN_CLASS, REF_WIN_MAGIC, cmd)
}

#[allow(dead_code)]
pub fn send_ref_command(command: &str) -> io::Result<()> {
    send_control_command(REF_SOCKET, REF_WIN_CLASS, REF_WIN_MAGIC, command)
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
        let dir = std::env::temp_dir().join(format!(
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
