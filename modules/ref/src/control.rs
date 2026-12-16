//! Local control command protocol for `omniput-ref`.
//!
//! Shared between the Linux Unix domain socket server and the Windows
//! `WM_COPYDATA` message window.

/// Control command sent from CLI flags or `omniput-gui` system tray.
#[derive(Debug, Clone, PartialEq)]
pub enum RefCommand {
    PinClipboard,
    PinPath(String),
    PickFiles,
    PickFolder,
    ToggleAll,
    ShowAll,
    HideAll,
    Clear,
    ToggleLock(String),
    SetOpacity { id: String, opacity: f32 },
    Close(String),
    Quit,
}

/// Parses a single UTF-8 control command line.
pub fn parse_command(raw: &str) -> Option<RefCommand> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (verb_raw, arg_raw) = match trimmed.split_once(char::is_whitespace) {
        Some((v, a)) => {
            let arg = a.trim();
            (v, (!arg.is_empty()).then_some(arg))
        }
        None => (trimmed, None),
    };
    match verb_raw.to_ascii_lowercase().as_str() {
        "pin-clipboard" => Some(RefCommand::PinClipboard),
        "pin-path" => arg_raw.map(|p| RefCommand::PinPath(p.to_string())),
        "pick-files" => Some(RefCommand::PickFiles),
        "pick-folder" => Some(RefCommand::PickFolder),
        "toggle-all" => Some(RefCommand::ToggleAll),
        "show-all" => Some(RefCommand::ShowAll),
        "hide-all" => Some(RefCommand::HideAll),
        "clear" => Some(RefCommand::Clear),
        "toggle-lock" => arg_raw.map(|id| RefCommand::ToggleLock(id.to_string())),
        "set-opacity" => {
            let rest = arg_raw?;
            let (id, val_str) = rest.split_once(char::is_whitespace)?;
            let val: f32 = val_str.trim().parse().ok()?;
            if !val.is_finite() {
                return None;
            }
            Some(RefCommand::SetOpacity {
                id: id.trim().to_string(),
                opacity: val,
            })
        }
        "close" => arg_raw.map(|id| RefCommand::Close(id.to_string())),
        "quit" => Some(RefCommand::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_command_covers_all_verbs() {
        assert_eq!(
            parse_command("pin-clipboard\n"),
            Some(RefCommand::PinClipboard)
        );
        assert_eq!(
            parse_command("pin-path /home/user/my ref/pose 01.png"),
            Some(RefCommand::PinPath(
                "/home/user/my ref/pose 01.png".to_string()
            ))
        );
        assert_eq!(parse_command("pin-path   "), None);
        assert_eq!(parse_command("pick-files"), Some(RefCommand::PickFiles));
        assert_eq!(parse_command("pick-folder"), Some(RefCommand::PickFolder));
        assert_eq!(parse_command("TOGGLE-ALL"), Some(RefCommand::ToggleAll));
        assert_eq!(parse_command("show-all"), Some(RefCommand::ShowAll));
        assert_eq!(parse_command("hide-all"), Some(RefCommand::HideAll));
        assert_eq!(parse_command("clear"), Some(RefCommand::Clear));
        assert_eq!(
            parse_command("toggle-lock ref-1"),
            Some(RefCommand::ToggleLock("ref-1".to_string()))
        );
        assert_eq!(
            parse_command("set-opacity ref-1 0.65"),
            Some(RefCommand::SetOpacity {
                id: "ref-1".to_string(),
                opacity: 0.65,
            })
        );
        assert_eq!(
            parse_command("close ref-1"),
            Some(RefCommand::Close("ref-1".to_string()))
        );
        assert_eq!(parse_command("quit"), Some(RefCommand::Quit));
        assert_eq!(parse_command("unknown"), None);
    }
}
