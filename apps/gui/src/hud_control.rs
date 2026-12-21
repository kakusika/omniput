//! Local pinned HUD visibility state reader and control client for `omniput-overlay`.
//!
//! Communicates directly with the running `omniput-overlay` process via its
//! per-user local control channel (Unix socket on Linux, `WM_COPYDATA` message
//! window on Windows) and reads `overlay-state.ctmt` to keep system tray
//! checkmarks synchronized with actual pinned HUD visibility.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use omniput_ipc::control::{send_control_command, user_state_file_path};
use serde::Deserialize;

use crate::overlay_editor::OverlayEditorState;
use crate::state::PinnedHudSummary;

const STATE_FILE_NAME: &str = "overlay-state.ctmt";
const OVERLAY_SOCKET: &str = "omniput-overlay.sock";
const OVERLAY_WIN_CLASS: &str = "OmniputOverlayControlWindow";
const OVERLAY_WIN_MAGIC: usize = 0x4F50_4F56; // "OPOV"

#[derive(Debug, Default, Deserialize)]
struct PinnedWindowStateRaw {
    #[serde(default)]
    hidden: bool,
}

#[derive(Debug, Default, Deserialize)]
struct OverlayStateRaw {
    #[serde(default)]
    pinned: BTreeMap<String, PinnedWindowStateRaw>,
}

/// Returns the default per-user path for `overlay-state.ctmt`, matching
/// `modules/overlay/src/state.rs`.
pub fn default_overlay_state_path() -> Option<PathBuf> {
    user_state_file_path(STATE_FILE_NAME)
}

/// Lightweight file metadata stamp `(len, modified)` for detecting external
/// updates to `overlay-state.ctmt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayStateStamp {
    len: u64,
    modified: Option<SystemTime>,
}

/// Reads the current metadata stamp of `overlay-state.ctmt` (or `None` if absent).
pub fn current_overlay_state_stamp() -> Option<OverlayStateStamp> {
    let path = default_overlay_state_path()?;
    let meta = fs::metadata(path).ok()?;
    Some(OverlayStateStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// Reads the set of pinned overlay IDs currently marked `hidden: true` in `path`.
pub fn load_hidden_pinned_ids(path: &Path) -> BTreeSet<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    let Ok(parsed) = cotomet::parse_file(&raw) else {
        return BTreeSet::new();
    };
    let Ok(state) = cotomet::from_value::<OverlayStateRaw>(parsed.body) else {
        return BTreeSet::new();
    };
    state
        .pinned
        .into_iter()
        .filter_map(|(id, st)| st.hidden.then_some(id))
        .collect()
}

/// Reads the set of hidden pinned overlay IDs from the default state path.
pub fn load_default_hidden_pinned_ids() -> BTreeSet<String> {
    default_overlay_state_path()
        .map(|p| load_hidden_pinned_ids(&p))
        .unwrap_or_default()
}

/// Extracts active pinned HUD summaries from the daemon's merged `overlay:`
/// cotomet section combined with local `hidden_ids`.
pub fn collect_pinned_huds(
    raw_cotomet: &str,
    hidden_ids: &BTreeSet<String>,
) -> Vec<PinnedHudSummary> {
    let editor = OverlayEditorState::load_from_merged_ctmt(raw_cotomet);
    if !editor.module_enabled {
        return Vec::new();
    }
    editor
        .overlays
        .iter()
        .filter(|entry| entry.enabled && entry.mode == "pinned")
        .map(|entry| PinnedHudSummary {
            id: entry.id.clone(),
            label: entry.display_name().to_string(),
            visible: !hidden_ids.contains(&entry.id),
        })
        .collect()
}

/// Toggles visibility of a single pinned HUD by ID.
pub fn toggle_pinned_hud(id: &str) -> io::Result<()> {
    send_overlay_command(&format!("toggle {id}"))
}

/// Shows or hides all active pinned HUDs at once.
pub fn set_all_pinned_huds_visible(visible: bool) -> io::Result<()> {
    let cmd = if visible {
        "show-all-pinned"
    } else {
        "hide-all-pinned"
    };
    send_overlay_command(cmd)
}

pub fn send_overlay_command(command: &str) -> io::Result<()> {
    send_control_command(OVERLAY_SOCKET, OVERLAY_WIN_CLASS, OVERLAY_WIN_MAGIC, command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_state_path(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!(
                "omniput-gui-hud-state-{tag}-{}-{stamp}",
                std::process::id()
            ))
            .join(STATE_FILE_NAME)
    }

    #[test]
    fn load_hidden_pinned_ids_reads_state_file() {
        let path = temp_state_path("read");
        assert!(load_hidden_pinned_ids(&path).is_empty());

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "// Managed by omniput-overlay.\npinned: (\n  hud-a: (hidden: true)\n  hud-b: (locked: true)\n)\n",
        )
        .unwrap();

        let hidden = load_hidden_pinned_ids(&path);
        assert!(hidden.contains("hud-a"));
        assert!(!hidden.contains("hud-b"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn collect_pinned_huds_extracts_active_pinned_entries_with_visibility() {
        let raw = r#"(
  enabled: true
  overlays: (
    (
      id: "quick"
      name: "Quick Menu"
      enabled: true
      mode: "popup"
      style: "radial"
    )
    (
      id: "hud-main"
      name: "Main HUD"
      enabled: true
      mode: "pinned"
      style: "sectioned_grid"
    )
    (
      id: "hud-aux"
      name: ""
      enabled: true
      mode: "pinned"
      style: "grid"
    )
    (
      id: "hud-disabled"
      name: "Disabled HUD"
      enabled: false
      mode: "pinned"
      style: "grid"
    )
  )
)"#;
        let mut hidden = BTreeSet::new();
        hidden.insert("hud-aux".to_string());

        let huds = collect_pinned_huds(raw, &hidden);
        assert_eq!(
            huds,
            vec![
                PinnedHudSummary {
                    id: "hud-main".to_string(),
                    label: "Main HUD".to_string(),
                    visible: true,
                },
                PinnedHudSummary {
                    id: "hud-aux".to_string(),
                    label: "hud-aux".to_string(),
                    visible: false,
                },
            ]
        );
    }

    #[test]
    fn collect_pinned_huds_returns_empty_when_module_disabled() {
        let raw = r#"(
  enabled: false
  pinned: (
    enabled: true
    style: "sectioned_grid"
    anchor: "bottom-right"
  )
)"#;
        let huds = collect_pinned_huds(raw, &BTreeSet::new());
        assert!(huds.is_empty());
    }
}
