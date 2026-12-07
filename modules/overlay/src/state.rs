//! Per-PC local persistent state for `omniput-overlay` (`overlay-state.ctmt`).
//!
//! Stores user-dragged pinned HUD coordinates separately from declarative
//! `config.ctmt` (which may be read-only under NixOS / home-manager).

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::DEFAULT_PINNED_ID;

const STATE_FILE_NAME: &str = "overlay-state.ctmt";
const STATE_HEADER: &str = "// Managed by omniput-overlay. Local pinned HUD position state.\n";

/// Saved top-left position of a persistent pinned HUD.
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
    /// Legacy single-HUD position field (migrated into `pinned_positions["default-pinned"]` on load).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_position: Option<PinnedPosition>,
    /// Per-overlay saved pinned HUD coordinates keyed by overlay `id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pinned_positions: BTreeMap<String, PinnedPosition>,
}

impl OverlayState {
    /// Returns the saved pinned HUD position for `id`, if any.
    pub fn get_pinned_position(&self, id: &str) -> Option<PinnedPosition> {
        self.pinned_positions.get(id).copied()
    }

    /// Saves a pinned HUD position for `id`.
    pub fn set_pinned_position(&mut self, id: &str, pos: PinnedPosition) {
        self.pinned_position = None;
        self.pinned_positions.insert(id.to_string(), pos);
    }

    /// Removes the saved pinned HUD position for `id`.
    pub fn remove_pinned_position(&mut self, id: &str) {
        self.pinned_position = None;
        self.pinned_positions.remove(id);
    }

    /// Returns `true` when no persistent state is stored.
    pub fn is_empty(&self) -> bool {
        self.pinned_position.is_none() && self.pinned_positions.is_empty()
    }

    fn migrate_legacy(&mut self) {
        if self.pinned_positions.is_empty()
            && let Some(pos) = self.pinned_position.take()
        {
            self.pinned_positions
                .insert(DEFAULT_PINNED_ID.to_string(), pos);
        } else {
            self.pinned_position = None;
        }
    }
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
            Ok(mut state) => {
                state.migrate_legacy();
                state
            }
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

/// Loads [`OverlayState`] from the default state path, returning default state on error.
pub fn load_overlay_state() -> OverlayState {
    default_state_path()
        .map(|path| load_state(&path))
        .unwrap_or_default()
}

/// Persists `state` atomically to `path` (or removes `path` when empty).
pub fn save_state(path: &Path, state: &OverlayState) -> io::Result<()> {
    if state.is_empty() {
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

/// Saves `state` to the default state path, logging any error to stderr.
pub fn save_overlay_state(state: &OverlayState) {
    let Some(path) = default_state_path() else {
        return;
    };
    if let Err(err) = save_state(&path, state) {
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

        let mut saved = OverlayState::default();
        saved.set_pinned_position("hud-a", PinnedPosition { x: 420, y: 128 });
        saved.set_pinned_position("hud-b", PinnedPosition { x: -320, y: 64 });
        assert!(!saved.is_empty());
        save_state(&path, &saved).expect("save state");
        let loaded = load_state(&path);
        assert_eq!(loaded, saved);
        assert_eq!(
            loaded.get_pinned_position("hud-a"),
            Some(PinnedPosition { x: 420, y: 128 })
        );
        assert_eq!(
            loaded.get_pinned_position("hud-b"),
            Some(PinnedPosition { x: -320, y: 64 })
        );

        // Removing one entry preserves the other.
        saved.remove_pinned_position("hud-a");
        save_state(&path, &saved).expect("overwrite state");
        let after_remove = load_state(&path);
        assert_eq!(after_remove.get_pinned_position("hud-a"), None);
        assert_eq!(
            after_remove.get_pinned_position("hud-b"),
            Some(PinnedPosition { x: -320, y: 64 })
        );

        // Clearing all entries removes the state file cleanly.
        saved.remove_pinned_position("hud-b");
        assert!(saved.is_empty());
        save_state(&path, &saved).expect("clear state");
        assert!(!path.exists());
        assert_eq!(load_state(&path), OverlayState::default());

        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn legacy_pinned_position_migrates_to_default_pinned_id() {
        let path = temp_state_path("legacy-migrate");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "pinned_position: (x: 150, y: 240)\n").unwrap();

        let loaded = load_state(&path);
        assert!(loaded.pinned_position.is_none());
        assert_eq!(
            loaded.get_pinned_position(DEFAULT_PINNED_ID),
            Some(PinnedPosition { x: 150, y: 240 })
        );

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
