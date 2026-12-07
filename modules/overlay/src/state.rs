//! Per-PC local persistent state for `omniput-overlay` (`overlay-state.ctmt`).
//!
//! Stores per-overlay local pinned HUD geometry, lock state, and visibility
//! separately from declarative `config.ctmt` (which may be read-only under
//! NixOS / home-manager).

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const STATE_FILE_NAME: &str = "overlay-state.ctmt";
const STATE_HEADER: &str = "// Managed by omniput-overlay. Local pinned HUD window state.\n";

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

/// Saved logical window dimensions of a persistent pinned HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedSize {
    pub width: u32,
    pub height: u32,
}

/// Per-overlay local persistent state for a pinned HUD.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedWindowState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<PinnedPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<PinnedSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
}

impl PinnedWindowState {
    /// Returns `true` when all fields are at their default/empty values.
    pub fn is_empty(&self) -> bool {
        self.position.is_none()
            && self.size.is_none()
            && self.locked.is_none()
            && !self.hidden
    }
}

const fn is_false(v: &bool) -> bool {
    !*v
}

/// Local persistent state for `omniput-overlay`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayState {
    /// Per-overlay saved pinned HUD state keyed by overlay `id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pinned: BTreeMap<String, PinnedWindowState>,
}

impl OverlayState {
    /// Returns the saved pinned window state for `id`, if any.
    #[allow(dead_code)]
    pub fn get_pinned(&self, id: &str) -> Option<&PinnedWindowState> {
        self.pinned.get(id)
    }

    /// Returns the saved pinned HUD position for `id`, if any.
    pub fn get_pinned_position(&self, id: &str) -> Option<PinnedPosition> {
        self.pinned.get(id).and_then(|s| s.position)
    }

    /// Returns the saved pinned HUD size for `id`, if any.
    pub fn get_pinned_size(&self, id: &str) -> Option<PinnedSize> {
        self.pinned.get(id).and_then(|s| s.size)
    }

    /// Returns the effective locked state for `id`, falling back to `default_locked`.
    pub fn is_pinned_locked(&self, id: &str, default_locked: bool) -> bool {
        self.pinned
            .get(id)
            .and_then(|s| s.locked)
            .unwrap_or(default_locked)
    }

    /// Returns `true` if the pinned HUD `id` is locally hidden.
    pub fn is_pinned_hidden(&self, id: &str) -> bool {
        self.pinned.get(id).is_some_and(|s| s.hidden)
    }

    /// Saves a pinned HUD position for `id`.
    pub fn set_position(&mut self, id: &str, pos: PinnedPosition) {
        self.pinned.entry(id.to_string()).or_default().position = Some(pos);
    }

    /// Saves a pinned HUD size for `id`.
    pub fn set_size(&mut self, id: &str, size: PinnedSize) {
        self.pinned.entry(id.to_string()).or_default().size = Some(size);
    }

    /// Saves a pinned HUD lock state for `id`.
    pub fn set_locked(&mut self, id: &str, locked: bool) {
        self.pinned.entry(id.to_string()).or_default().locked = Some(locked);
    }

    /// Sets whether the pinned HUD `id` is locally hidden, pruning empty entries.
    pub fn set_hidden(&mut self, id: &str, hidden: bool) {
        if hidden {
            self.pinned.entry(id.to_string()).or_default().hidden = true;
        } else if let Some(entry) = self.pinned.get_mut(id) {
            entry.hidden = false;
            if entry.is_empty() {
                self.pinned.remove(id);
            }
        }
    }

    /// Clears saved position and size for `id` while preserving `locked` and `hidden`.
    /// Prunes the entry if it becomes empty.
    pub fn reset_geometry(&mut self, id: &str) {
        if let Some(entry) = self.pinned.get_mut(id) {
            entry.position = None;
            entry.size = None;
            if entry.is_empty() {
                self.pinned.remove(id);
            }
        }
    }

    /// Removes all empty entries from `pinned`.
    pub fn prune(&mut self) {
        self.pinned.retain(|_, v| !v.is_empty());
    }

    /// Returns `true` when no persistent state is stored.
    pub fn is_empty(&self) -> bool {
        self.pinned.values().all(PinnedWindowState::is_empty)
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
                state.prune();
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
    let mut normalized = state.clone();
    normalized.prune();

    if normalized.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }

    let body = cotomet::to_string(&normalized).map_err(io::Error::other)?;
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
    fn save_load_and_prune_round_trip() {
        let path = temp_state_path("roundtrip");
        assert_eq!(load_state(&path), OverlayState::default());

        let mut saved = OverlayState::default();
        saved.set_position("hud-a", PinnedPosition { x: 420, y: 128 });
        saved.set_size(
            "hud-a",
            PinnedSize {
                width: 360,
                height: 210,
            },
        );
        saved.set_locked("hud-a", true);
        saved.set_position("hud-b", PinnedPosition { x: -320, y: 64 });
        saved.set_hidden("hud-b", true);

        assert!(!saved.is_empty());
        save_state(&path, &saved).expect("save state");
        let loaded = load_state(&path);
        assert_eq!(loaded, saved);
        assert_eq!(
            loaded.get_pinned_position("hud-a"),
            Some(PinnedPosition { x: 420, y: 128 })
        );
        assert_eq!(
            loaded.get_pinned_size("hud-a"),
            Some(PinnedSize {
                width: 360,
                height: 210
            })
        );
        assert!(loaded.is_pinned_locked("hud-a", false));
        assert!(!loaded.is_pinned_hidden("hud-a"));
        assert!(loaded.is_pinned_hidden("hud-b"));
        assert!(!loaded.is_pinned_locked("hud-b", false));
        assert!(loaded.is_pinned_locked("hud-b", true));

        // reset_geometry clears position & size while preserving locked/hidden.
        saved.reset_geometry("hud-a");
        assert_eq!(saved.get_pinned_position("hud-a"), None);
        assert_eq!(saved.get_pinned_size("hud-a"), None);
        assert!(saved.is_pinned_locked("hud-a", false));

        // Resetting geometry on an entry with only geometry prunes it completely.
        saved.set_hidden("hud-b", false);
        saved.reset_geometry("hud-b");
        assert!(saved.get_pinned("hud-b").is_none());

        // Clearing the last field removes the state file cleanly on save.
        saved.pinned.clear();
        assert!(saved.is_empty());
        save_state(&path, &saved).expect("clear state");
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
        fs::write(&path, "pinned: (not_a_valid_field: 123\n").unwrap();

        assert_eq!(load_state(&path), OverlayState::default());

        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}
