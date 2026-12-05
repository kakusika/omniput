//! Start/stop `omniput-daemon` service from the system tray.

use std::path::PathBuf;
use std::process::Command;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAction {
    Start,
    Stop,
}

fn cli_binary_path() -> PathBuf {
    let exe_name = if cfg!(target_os = "windows") {
        "omniput.exe"
    } else {
        "omniput"
    };
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(exe_name)
}

pub fn run_daemon_action(action: DaemonAction) -> Result<(), String> {
    let subcmd = match action {
        DaemonAction::Start => "start",
        DaemonAction::Stop => "stop",
    };
    let cli = cli_binary_path();
    let mut cmd = Command::new(&cli);
    cmd.args(["service", subcmd]);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("failed to run `{}` service {subcmd}: {e}", cli.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        return Err(detail);
    }
    Ok(())
}
