//! Local control command protocol shared by Linux (Unix socket) and Windows
//! (`WM_COPYDATA` message-only window) for `omniput-overlay`.

use crate::config::{OverlayConfig, OverlayEntryConfig, OverlayMode};
use crate::state::OverlayState;

/// Control command received from `--toggle`, `omniput-gui` tray, or internal wakeups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    Toggle(Option<String>),
    Open(Option<String>),
    Show(String),
    Hide(String),
    ShowAllPinned,
    HideAllPinned,
    ToggleAllPinned,
    Close,
    Press(Option<String>),
    Release(Option<String>),
    Reload,
    Refresh,
}

/// Parses a single text control command line.
pub fn parse_control_command(raw: &str) -> Option<ControlCommand> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (verb_raw, arg_raw) = match trimmed.split_once(char::is_whitespace) {
        Some((v, a)) => {
            let id = a.trim();
            (v, (!id.is_empty()).then(|| id.to_string()))
        }
        None => (trimmed, None),
    };
    match verb_raw.to_ascii_lowercase().as_str() {
        "toggle" => Some(ControlCommand::Toggle(arg_raw)),
        "open" => Some(ControlCommand::Open(arg_raw)),
        "show" => arg_raw.map(ControlCommand::Show),
        "hide" => arg_raw.map(ControlCommand::Hide),
        "show-all-pinned" => Some(ControlCommand::ShowAllPinned),
        "hide-all-pinned" => Some(ControlCommand::HideAllPinned),
        "toggle-all-pinned" => Some(ControlCommand::ToggleAllPinned),
        "close" => Some(ControlCommand::Close),
        "press" => Some(ControlCommand::Press(arg_raw)),
        "release" => Some(ControlCommand::Release(arg_raw)),
        "reload" => Some(ControlCommand::Reload),
        "refresh" => Some(ControlCommand::Refresh),
        _ => None,
    }
}

/// Returns all currently active pinned HUD entries (respecting `pin_now` fallback).
pub fn resolve_active_pinned_entries(
    cfg: &OverlayConfig,
    pin_now: bool,
) -> Vec<OverlayEntryConfig> {
    let mut pinned: Vec<OverlayEntryConfig> = cfg
        .resolved_overlays()
        .into_iter()
        .filter(|e| e.enabled && e.mode == OverlayMode::Pinned)
        .collect();
    if pinned.is_empty() && pin_now {
        pinned.push(cfg.fallback_pinned_entry());
    }
    pinned
}

/// Explicitly sets the hidden flag for a single pinned HUD if `requested_id`
/// matches an active pinned entry.
///
/// Returns `Some(changed)` when `requested_id` matched a pinned entry, or
/// `None` if no active pinned entry has that ID.
pub fn apply_pinned_set_hidden(
    cfg: &OverlayConfig,
    pin_now: bool,
    overlay_state: &mut OverlayState,
    requested_id: &str,
    hidden: bool,
) -> Option<bool> {
    let entries = resolve_active_pinned_entries(cfg, pin_now);
    entries.iter().find(|e| e.id == requested_id)?;
    let was_hidden = overlay_state.is_pinned_hidden(requested_id);
    if was_hidden == hidden {
        return Some(false);
    }
    overlay_state.set_hidden(requested_id, hidden);
    Some(true)
}

/// Sets the hidden flag for every active pinned HUD.
///
/// Returns `true` if at least one pinned HUD changed visibility.
pub fn apply_pinned_set_all_hidden(
    cfg: &OverlayConfig,
    pin_now: bool,
    overlay_state: &mut OverlayState,
    hidden: bool,
) -> bool {
    let entries = resolve_active_pinned_entries(cfg, pin_now);
    let mut changed = false;
    for entry in &entries {
        if overlay_state.is_pinned_hidden(&entry.id) != hidden {
            overlay_state.set_hidden(&entry.id, hidden);
            changed = true;
        }
    }
    changed
}

/// Toggles all active pinned HUDs: hides all if any is currently visible,
/// otherwise shows all.
///
/// Returns `true` if at least one pinned HUD changed visibility.
pub fn apply_pinned_toggle_all(
    cfg: &OverlayConfig,
    pin_now: bool,
    overlay_state: &mut OverlayState,
) -> bool {
    let entries = resolve_active_pinned_entries(cfg, pin_now);
    if entries.is_empty() {
        return false;
    }
    let any_visible = entries
        .iter()
        .any(|e| !overlay_state.is_pinned_hidden(&e.id));
    apply_pinned_set_all_hidden(cfg, pin_now, overlay_state, any_visible)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_control_command_handles_all_verbs() {
        assert_eq!(
            parse_control_command("toggle"),
            Some(ControlCommand::Toggle(None))
        );
        assert_eq!(
            parse_control_command("toggle hud-1\n"),
            Some(ControlCommand::Toggle(Some("hud-1".to_string())))
        );
        assert_eq!(
            parse_control_command("show hud-1"),
            Some(ControlCommand::Show("hud-1".to_string()))
        );
        assert_eq!(parse_control_command("show"), None);
        assert_eq!(
            parse_control_command("hide hud-1"),
            Some(ControlCommand::Hide("hud-1".to_string()))
        );
        assert_eq!(parse_control_command("hide   "), None);
        assert_eq!(
            parse_control_command("show-all-pinned"),
            Some(ControlCommand::ShowAllPinned)
        );
        assert_eq!(
            parse_control_command("HIDE-ALL-PINNED\r\n"),
            Some(ControlCommand::HideAllPinned)
        );
        assert_eq!(
            parse_control_command("toggle-all-pinned"),
            Some(ControlCommand::ToggleAllPinned)
        );
        assert_eq!(parse_control_command("close"), Some(ControlCommand::Close));
        assert_eq!(parse_control_command("unknown"), None);
        assert_eq!(parse_control_command("   "), None);
    }

    fn config_with_two_pinned_huds() -> OverlayConfig {
        let mut cfg = OverlayConfig::default();
        let mut hud_a = cfg.fallback_pinned_entry();
        hud_a.id = "hud-a".to_string();
        hud_a.enabled = true;
        let mut hud_b = cfg.fallback_pinned_entry();
        hud_b.id = "hud-b".to_string();
        hud_b.enabled = true;
        let mut hud_disabled = cfg.fallback_pinned_entry();
        hud_disabled.id = "hud-off".to_string();
        hud_disabled.enabled = false;
        cfg.overlays = vec![hud_a, hud_b, hud_disabled];
        cfg
    }

    #[test]
    fn bulk_and_explicit_pinned_visibility_helpers_work() {
        let cfg = config_with_two_pinned_huds();
        let mut st = OverlayState::default();

        // Hide one explicitly.
        assert_eq!(
            apply_pinned_set_hidden(&cfg, false, &mut st, "hud-a", true),
            Some(true)
        );
        assert_eq!(
            apply_pinned_set_hidden(&cfg, false, &mut st, "hud-a", true),
            Some(false)
        );
        assert!(st.is_pinned_hidden("hud-a"));
        assert!(!st.is_pinned_hidden("hud-b"));

        // Disabled/unknown IDs return None.
        assert_eq!(
            apply_pinned_set_hidden(&cfg, false, &mut st, "hud-off", true),
            None
        );
        assert_eq!(
            apply_pinned_set_hidden(&cfg, false, &mut st, "missing", true),
            None
        );

        // Toggle all when one is still visible -> hides all.
        assert!(apply_pinned_toggle_all(&cfg, false, &mut st));
        assert!(st.is_pinned_hidden("hud-a"));
        assert!(st.is_pinned_hidden("hud-b"));

        // Toggle all when all are hidden -> shows all.
        assert!(apply_pinned_toggle_all(&cfg, false, &mut st));
        assert!(!st.is_pinned_hidden("hud-a"));
        assert!(!st.is_pinned_hidden("hud-b"));

        // Bulk hide / show idempotency.
        assert!(apply_pinned_set_all_hidden(&cfg, false, &mut st, true));
        assert!(!apply_pinned_set_all_hidden(&cfg, false, &mut st, true));
        assert!(apply_pinned_set_all_hidden(&cfg, false, &mut st, false));
        assert!(!apply_pinned_set_all_hidden(&cfg, false, &mut st, false));
    }
}
