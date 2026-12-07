//! Per-PC local persistent state for `omniput-overlay` (`overlay-state.ctmt`).
//!
//! Stores user-dragged pinned HUD coordinates separately from declarative
//! `config.ctmt` (which may be read-only under NixOS / home-manager).

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const STATE_FILE_NAME: &str = "overlay-state.ctmt";
const STATE_HEADER: &str = "// Managed by omniput-overlay. Local pinned HUD position state.\n";

/// Saved top-left position of the persistent pinned HUD.
///
/// - On Linux (Wayland), logical pixels relative to the monitor's top-left corner.
/// - On Windows, physical virtual-desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedPosition {
    pub x: i32,
    pub y: i32,
}

/// Local persistent state for `omniput-overlay`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_position: Option<PinnedPosition>,
}

/// Returns the default per-user path for `overlay-state.ctmt`:
/// - Linux / Unix: `$XDG_STATE_HOME/omniput/overlay-state.ctmt`
///   (fallback `$HOME/.local/state/omniput/overlay-state.ctmt`)
/// - Windows: `%LOCALAPPDATA%\omniput\overlay-state.ctmt`
pub fn default_state_path() -> Option<PathBuf> {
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

/// Loads [`OverlayState`] from `path`, returning [`OverlayState::default()`]
/// if the file does not exist or cannot be parsed.
pub fn load_state(path: &Path) -> OverlayState {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return OverlayState::default(),
        Err(err) => {
            eprintln!(
                "omniput-overlay: failed to read state {}: {err}",
                path.display()
            );
            return OverlayState::default();
        }
    };

    match cotomet::parse_file(&raw) {
        Ok(parsed) => match cotomet::from_value::<OverlayState>(parsed.body) {
            Ok(state) => state,
            Err(err) => {
                eprintln!(
                    "omniput-overlay: ignoring invalid state in {}: {err}",
                    path.display()
                );
                OverlayState::default()
            }
        },
        Err(err) => {
            eprintln!(
                "omniput-overlay: ignoring malformed state in {}: {err}",
                path.display()
            );
            OverlayState::default()
        }
    }
}

/// Loads the saved pinned HUD position from the default state path, if any.
pub fn load_pinned_position() -> Option<PinnedPosition> {
    let path = default_state_path()?;
    load_state(&path).pinned_position
}

/// Persists `state` atomically to `path` (or removes `path` when empty).
pub fn save_state(path: &Path, state: &OverlayState) -> io::Result<()> {
    if state.pinned_position.is_none() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }

    let body = cotomet::to_string(state).map_err(io::Error::other)?;
    let mut rendered = String::with_capacity(STATE_HEADER.len() + body.len() + 1);
    rendered.push_str(STATE_HEADER);
    rendered.push_str(&body);
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(STATE_FILE_NAME);
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, rendered.as_bytes())?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Saves (or clears when `None`) the pinned HUD position at the default state path.
pub fn save_pinned_position(pos: Option<PinnedPosition>) {
    let Some(path) = default_state_path() else {
        return;
    };
    let state = OverlayState {
        pinned_position: pos,
    };
    if let Err(err) = save_state(&path, &state) {
        eprintln!(
            "omniput-overlay: failed to save state {}: {err}",
            path.display()
        );
    }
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
        env::temp_dir()
            .join(format!(
                "omniput-overlay-state-{tag}-{}-{stamp}",
                std::process::id()
            ))
            .join(STATE_FILE_NAME)
    }

    #[test]
    fn save_load_and_clear_round_trip() {
        let path = temp_state_path("roundtrip");
        assert_eq!(load_state(&path), OverlayState::default());

        let saved = OverlayState {
            pinned_position: Some(PinnedPosition { x: 420, y: 128 }),
        };
        save_state(&path, &saved).expect("save state");
        assert_eq!(load_state(&path), saved);

        // Overwrite with negative coordinates (valid on multi-monitor Windows setups).
        let moved = OverlayState {
            pinned_position: Some(PinnedPosition { x: -320, y: 64 }),
        };
        save_state(&path, &moved).expect("overwrite state");
        assert_eq!(load_state(&path), moved);

        // Clearing removes the state file cleanly.
        save_state(&path, &OverlayState::default()).expect("clear state");
        assert!(!path.exists());
        assert_eq!(load_state(&path), OverlayState::default());

        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn corrupt_state_file_falls_back_to_default() {
        let path = temp_state_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "pinned_position: (not_a_valid_field: 123\n").unwrap();

        assert_eq!(load_state(&path), OverlayState::default());

        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}
