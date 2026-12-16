//! Local control command protocol for `omniput-drop`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropCommand {
    Open,
    Close,
    SendPath(String),
    PickAndSend,
    Quit,
}

pub fn parse_command(raw: &str) -> Option<DropCommand> {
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
        "open" => Some(DropCommand::Open),
        "close" => Some(DropCommand::Close),
        "send" => arg_raw.map(|p| DropCommand::SendPath(p.to_string())),
        "pick-send" => Some(DropCommand::PickAndSend),
        "quit" => Some(DropCommand::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_command_handles_all_verbs() {
        assert_eq!(parse_command("open\n"), Some(DropCommand::Open));
        assert_eq!(parse_command("close"), Some(DropCommand::Close));
        assert_eq!(
            parse_command("send /tmp/my file.png"),
            Some(DropCommand::SendPath("/tmp/my file.png".to_string()))
        );
        assert_eq!(parse_command("send   "), None);
        assert_eq!(parse_command("pick-send"), Some(DropCommand::PickAndSend));
        assert_eq!(parse_command("quit"), Some(DropCommand::Quit));
        assert_eq!(parse_command("unknown"), None);
    }
}
