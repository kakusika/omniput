//! Which display has focus, as reported by Hyprland's IPC sockets.

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use serde::Deserialize;

use crate::ipc::TabletInput;

#[derive(Deserialize)]
struct Monitor {
    name: String,
    focused: bool,
}

fn socket_path(name: &str) -> Option<PathBuf> {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")?;
    let signature = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    Some(
        PathBuf::from(runtime_dir)
            .join("hypr")
            .join(signature)
            .join(name),
    )
}

fn query_focused_display() -> Option<String> {
    let mut stream = UnixStream::connect(socket_path(".socket.sock")?).ok()?;
    stream.write_all(b"j/monitors").ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    parse_focused_display(&response)
}

fn parse_focused_display(monitors: &str) -> Option<String> {
    let monitors: Vec<Monitor> = serde_json::from_str(monitors).ok()?;
    monitors.into_iter().find(|m| m.focused).map(|m| m.name)
}

/// Display name in a `focusedmon>>NAME,WORKSPACE` event line.
fn parse_focus_event(line: &str) -> Option<&str> {
    let (name, _workspace) = line.strip_prefix("focusedmon>>")?.split_once(',')?;
    Some(name)
}

/// Reports the focused display now and whenever it changes. Without Hyprland
/// nothing is reported, and the `focused` target covers the whole desktop.
pub fn spawn_focus_listener(tx: Sender<TabletInput>, wake: impl Fn() + Send + 'static) {
    std::thread::Builder::new()
        .name("tablet-focus".into())
        .spawn(move || {
            let Some(events) =
                socket_path(".socket2.sock").and_then(|p| UnixStream::connect(p).ok())
            else {
                return;
            };
            let report = |name: String| {
                let _ = tx.send(TabletInput::FocusedDisplay(name));
                wake();
            };
            // Asked only after subscribing, so no change can slip in between.
            if let Some(name) = query_focused_display() {
                report(name);
            }
            let mut reader = BufReader::new(events);
            let mut line = Vec::new();
            while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
                // Other events may carry window titles that are not UTF-8.
                if let Ok(text) = std::str::from_utf8(&line)
                    && let Some(name) = parse_focus_event(text.trim_end())
                {
                    report(name.to_string());
                }
                line.clear();
            }
        })
        .expect("failed to spawn tablet focus listener");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_focused_display_from_queries_and_events() {
        let monitors = r#"[{"name":"DP-3","focused":false},{"name":"HDMI-A-1","focused":true}]"#;
        assert_eq!(parse_focused_display(monitors).as_deref(), Some("HDMI-A-1"));
        assert_eq!(parse_focus_event("focusedmon>>DP-3,2"), Some("DP-3"));
        assert_eq!(parse_focus_event("focusedmonv2>>DP-3,2"), None);
        assert_eq!(parse_focus_event("workspace>>2"), None);
    }
}
