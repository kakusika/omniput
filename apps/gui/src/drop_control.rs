//! Local control client for `omniput-drop`, auto-launching the daemon if needed.

use std::io;

use omniput_ipc::control::{dispatch_or_launch, send_control_command};

use crate::state::DropAction;

const DROP_BIN: &str = "omniput-drop";
const DROP_SOCKET: &str = "omniput-drop.sock";
const DROP_WIN_CLASS: &str = "OmniputDropControlWindow";
const DROP_WIN_MAGIC: usize = 0x4F50_4452; // "OPDR"

pub fn dispatch_drop_action(action: DropAction) -> io::Result<()> {
    let cmd = match action {
        DropAction::OpenZone => "open",
        DropAction::PickAndSend => "pick-send",
    };
    dispatch_or_launch(DROP_BIN, DROP_SOCKET, DROP_WIN_CLASS, DROP_WIN_MAGIC, cmd)
}

#[allow(dead_code)]
pub fn send_drop_command(command: &str) -> io::Result<()> {
    send_control_command(DROP_SOCKET, DROP_WIN_CLASS, DROP_WIN_MAGIC, command)
}
