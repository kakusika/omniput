//! Windows system tray (`Shell_NotifyIconW`) and balloon notification helper.
//!
//! All Win32 FFI is isolated in this module. Also hosts the hidden window
//! (`OmniputGuiTrayWindow`) that `single_instance` uses to ask an existing
//! instance to show its main window.

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, IDI_APPLICATION, LoadIconW, MF_CHECKED,
    MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTALIGN, TrackPopupMenu, TranslateMessage, WM_APP, WM_DESTROY,
    WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
};

use crate::gui_warn;
use crate::ipc::CommandSender;
use crate::state::{DropAction, FocusTarget, GuiCommand, GuiState, RefBoardAction};

pub const WINDOW_CLASS_NAME: &str = "OmniputGuiTrayWindow";
pub const WM_APP_SHOW_WINDOW: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const WM_APP_SHUTDOWN: u32 = WM_APP + 3;
const TRAY_ICON_ID: u32 = 1;
static WM_TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

const CMD_RETURN_HOME: u32 = 1001;
const CMD_ACCEPT_PAIRING: u32 = 1002;
const CMD_SHOW_WINDOW: u32 = 1003;
const CMD_QUIT: u32 = 1004;
const CMD_START_DAEMON: u32 = 1005;
const CMD_STOP_DAEMON: u32 = 1006;
const CMD_HUD_SHOW_ALL: u32 = 1007;
const CMD_HUD_HIDE_ALL: u32 = 1008;
const CMD_REF_PIN_CLIPBOARD: u32 = 1009;
const CMD_REF_PICK_FILES: u32 = 1010;
const CMD_REF_PICK_FOLDER: u32 = 1011;
const CMD_REF_TOGGLE_ALL: u32 = 1012;
const CMD_REF_CLEAR: u32 = 1013;
const CMD_DROP_OPEN: u32 = 1014;
const CMD_DROP_PICK_SEND: u32 = 1015;
const CMD_PEER_BASE: u32 = 2000;
const CMD_HUD_BASE: u32 = 3000;

struct TrayShared {
    state: Mutex<GuiState>,
    cmd_tx: CommandSender,
    on_action: Arc<dyn Fn() + Send + Sync>,
}

static TRAY_SHARED: OnceLock<Arc<TrayShared>> = OnceLock::new();

#[derive(Clone)]
pub struct WindowsTrayHandle {
    hwnd: Arc<AtomicIsize>,
    shared: Arc<TrayShared>,
}

pub fn spawn(cmd_tx: CommandSender, on_action: Box<dyn Fn() + Send + Sync>) -> WindowsTrayHandle {
    let shared = Arc::new(TrayShared {
        state: Mutex::new(GuiState::default()),
        cmd_tx,
        on_action: Arc::from(on_action),
    });
    let _ = TRAY_SHARED.set(Arc::clone(&shared));

    let hwnd_cell = Arc::new(AtomicIsize::new(0));
    let hwnd_thread = Arc::clone(&hwnd_cell);

    let _ = thread::Builder::new()
        .name("omniput-gui-win-tray".into())
        .spawn(move || run_tray_thread(hwnd_thread));

    WindowsTrayHandle {
        hwnd: hwnd_cell,
        shared,
    }
}

impl WindowsTrayHandle {
    pub fn update(&self, new_state: &GuiState) {
        if let Ok(mut guard) = self.shared.state.lock() {
            *guard = new_state.clone();
        }
        let hwnd = self.hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            let tip = new_state.tray_tooltip();
            unsafe {
                update_tooltip(hwnd, &tip);
            }
        }
    }

    pub fn show_balloon(&self, title: &str, body: &str, urgent: bool) {
        let hwnd = self.hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                send_balloon(hwnd, title, body, urgent);
            }
        }
    }

    pub fn shutdown(&self) {
        let hwnd = self.hwnd.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_SHUTDOWN, 0, 0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide_into(dst: &mut [u16], s: &str) {
    dst.fill(0);
    let max_chars = dst.len().saturating_sub(1);
    for (slot, ch) in dst.iter_mut().take(max_chars).zip(s.encode_utf16()) {
        *slot = ch;
    }
}

fn run_tray_thread(hwnd_cell: Arc<AtomicIsize>) {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide_null(WINDOW_CLASS_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let taskbar_created_w = to_wide_null("TaskbarCreated");
        WM_TASKBAR_CREATED.store(
            RegisterWindowMessageW(taskbar_created_w.as_ptr()),
            Ordering::Release,
        );

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            gui_warn!(
                "failed to create Windows tray window `{WINDOW_CLASS_NAME}`: {}",
                std::io::Error::last_os_error()
            );
            return;
        }

        hwnd_cell.store(hwnd as isize, Ordering::Release);
        add_tray_icon(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        remove_tray_icon(hwnd);
        hwnd_cell.store(0, Ordering::Release);
    }
}

unsafe fn add_tray_icon(hwnd: HWND) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        copy_wide_into(&mut nid.szTip, "omniput");
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            gui_warn!(
                "Shell_NotifyIconW(NIM_ADD) failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

unsafe fn update_tooltip(hwnd: HWND, tip: &str) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_TIP;
        copy_wide_into(&mut nid.szTip, tip);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn send_balloon(hwnd: HWND, title: &str, body: &str, urgent: bool) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = if urgent { NIIF_WARNING } else { NIIF_INFO };
        copy_wide_into(&mut nid.szInfoTitle, title);
        copy_wide_into(&mut nid.szInfo, body);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_SHOW_WINDOW => {
            if let Some(shared) = TRAY_SHARED.get() {
                let _ = shared.cmd_tx.send(GuiCommand::ShowWindow);
                (shared.on_action)();
            }
            0
        }
        WM_APP_SHUTDOWN => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            0
        }
        WM_APP_TRAY => {
            let event = lparam as u32;
            if event == WM_LBUTTONUP {
                if let Some(shared) = TRAY_SHARED.get() {
                    let _ = shared.cmd_tx.send(GuiCommand::ShowWindow);
                    (shared.on_action)();
                }
            } else if event == WM_RBUTTONUP {
                unsafe {
                    show_context_menu(hwnd);
                }
            }
            0
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            let taskbar_created = WM_TASKBAR_CREATED.load(Ordering::Acquire);
            if taskbar_created != 0 && msg == taskbar_created {
                unsafe {
                    add_tray_icon(hwnd);
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Some(shared) = TRAY_SHARED.get() else {
        return;
    };
    let snapshot = shared.state.lock().map(|s| s.clone()).unwrap_or_default();

    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }

        let summary_w = to_wide_null(&snapshot.summary_text());
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, summary_w.as_ptr());

        let online_peers: Vec<_> = if snapshot.network_capable {
            snapshot
                .peers
                .iter()
                .filter(|p| p.trusted && p.connected)
                .collect()
        } else {
            Vec::new()
        };

        if snapshot.network_capable {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());

            let is_remote = matches!(snapshot.focus, FocusTarget::Remote { .. });
            let home_flags = if snapshot.connected && is_remote {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            let home_w = to_wide_null("Return Home");
            let _ = AppendMenuW(menu, home_flags, CMD_RETURN_HOME as usize, home_w.as_ptr());

            let peers_menu = CreatePopupMenu();
            if !peers_menu.is_null() {
                if online_peers.is_empty() {
                    let empty_w = to_wide_null("(No online peers)");
                    let _ = AppendMenuW(peers_menu, MF_STRING | MF_GRAYED, 0, empty_w.as_ptr());
                } else {
                    for (idx, peer) in online_peers.iter().enumerate() {
                        let label = match peer.rtt_ms {
                            Some(rtt) => format!("{} ({} ms)", peer.name, rtt),
                            None => peer.name.clone(),
                        };
                        let label_w = to_wide_null(&label);
                        let _ = AppendMenuW(
                            peers_menu,
                            MF_STRING,
                            (CMD_PEER_BASE + idx as u32) as usize,
                            label_w.as_ptr(),
                        );
                    }
                }
                let go_w = to_wide_null("Go to");
                let go_flags = if snapshot.connected {
                    MF_POPUP
                } else {
                    MF_POPUP | MF_GRAYED
                };
                let _ = AppendMenuW(menu, go_flags, peers_menu as usize, go_w.as_ptr());
            }

            let accept_label = if snapshot.pairing_window_open {
                format!(
                    "Accepting Pairing ({}s)",
                    snapshot.pairing_window_remaining_secs
                )
            } else {
                "Accept Pairing (2m)".to_string()
            };
            let accept_flags = if snapshot.connected && !snapshot.pairing_window_open {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            let accept_w = to_wide_null(&accept_label);
            let _ = AppendMenuW(
                menu,
                accept_flags,
                CMD_ACCEPT_PAIRING as usize,
                accept_w.as_ptr(),
            );
        }

        let hud_controls_enabled = snapshot.connected
            && snapshot.overlay_config.registered
            && snapshot.overlay_config.enabled;
        if snapshot.pinned_huds.len() == 1 {
            let hud = &snapshot.pinned_huds[0];
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            let mut flags = MF_STRING | if hud.visible { MF_CHECKED } else { MF_UNCHECKED };
            if !hud_controls_enabled {
                flags |= MF_GRAYED;
            }
            let hud_w = to_wide_null(&format!("HUD: {}", hud.label));
            let _ = AppendMenuW(menu, flags, CMD_HUD_BASE as usize, hud_w.as_ptr());
        } else if snapshot.pinned_huds.len() > 1 {
            let hud_menu = CreatePopupMenu();
            if !hud_menu.is_null() {
                for (idx, hud) in snapshot.pinned_huds.iter().enumerate() {
                    let mut flags =
                        MF_STRING | if hud.visible { MF_CHECKED } else { MF_UNCHECKED };
                    if !hud_controls_enabled {
                        flags |= MF_GRAYED;
                    }
                    let label_w = to_wide_null(&hud.label);
                    let _ = AppendMenuW(
                        hud_menu,
                        flags,
                        (CMD_HUD_BASE + idx as u32) as usize,
                        label_w.as_ptr(),
                    );
                }
                let any_visible = snapshot.pinned_huds.iter().any(|h| h.visible);
                let all_visible = snapshot.pinned_huds.iter().all(|h| h.visible);
                let _ = AppendMenuW(hud_menu, MF_SEPARATOR, 0, std::ptr::null());
                let show_all_flags = if hud_controls_enabled && !all_visible {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                };
                let show_all_w = to_wide_null("Show All HUDs");
                let _ = AppendMenuW(
                    hud_menu,
                    show_all_flags,
                    CMD_HUD_SHOW_ALL as usize,
                    show_all_w.as_ptr(),
                );
                let hide_all_flags = if hud_controls_enabled && any_visible {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                };
                let hide_all_w = to_wide_null("Hide All HUDs");
                let _ = AppendMenuW(
                    hud_menu,
                    hide_all_flags,
                    CMD_HUD_HIDE_ALL as usize,
                    hide_all_w.as_ptr(),
                );

                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                let hud_top_w = to_wide_null("HUD");
                let hud_top_flags = if hud_controls_enabled {
                    MF_POPUP
                } else {
                    MF_POPUP | MF_GRAYED
                };
                let _ = AppendMenuW(menu, hud_top_flags, hud_menu as usize, hud_top_w.as_ptr());
            }
        }

        let ref_menu = CreatePopupMenu();
        if !ref_menu.is_null() {
            let has_refs = snapshot.ref_board.pin_count > 0;
            let clip_w = to_wide_null("Pin from Clipboard");
            let _ = AppendMenuW(
                ref_menu,
                MF_STRING,
                CMD_REF_PIN_CLIPBOARD as usize,
                clip_w.as_ptr(),
            );
            let files_w = to_wide_null("Pin Image Files...");
            let _ = AppendMenuW(
                ref_menu,
                MF_STRING,
                CMD_REF_PICK_FILES as usize,
                files_w.as_ptr(),
            );
            let folder_w = to_wide_null("Pin Folder...");
            let _ = AppendMenuW(
                ref_menu,
                MF_STRING,
                CMD_REF_PICK_FOLDER as usize,
                folder_w.as_ptr(),
            );
            let _ = AppendMenuW(ref_menu, MF_SEPARATOR, 0, std::ptr::null());
            let mut show_refs_flags = MF_STRING
                | if !snapshot.ref_board.all_hidden {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
            if !has_refs {
                show_refs_flags |= MF_GRAYED;
            }
            let show_refs_w = to_wide_null("Show Reference Images");
            let _ = AppendMenuW(
                ref_menu,
                show_refs_flags,
                CMD_REF_TOGGLE_ALL as usize,
                show_refs_w.as_ptr(),
            );
            let clear_refs_flags = if has_refs {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            let clear_refs_w = to_wide_null("Clear All References");
            let _ = AppendMenuW(
                ref_menu,
                clear_refs_flags,
                CMD_REF_CLEAR as usize,
                clear_refs_w.as_ptr(),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            let ref_top_w = to_wide_null("Ref Board");
            let _ = AppendMenuW(menu, MF_POPUP, ref_menu as usize, ref_top_w.as_ptr());
        }

        if snapshot.network_capable {
            let drop_menu = CreatePopupMenu();
            if !drop_menu.is_null() {
                let drop_item_flags = if snapshot.connected {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                };
                let open_w = to_wide_null("Open Drop Zone");
                let _ = AppendMenuW(
                    drop_menu,
                    drop_item_flags,
                    CMD_DROP_OPEN as usize,
                    open_w.as_ptr(),
                );
                let send_w = to_wide_null("Send Files...");
                let _ = AppendMenuW(
                    drop_menu,
                    drop_item_flags,
                    CMD_DROP_PICK_SEND as usize,
                    send_w.as_ptr(),
                );
                let drop_top_w = to_wide_null("Drop");
                let drop_top_flags = if snapshot.connected {
                    MF_POPUP
                } else {
                    MF_POPUP | MF_GRAYED
                };
                let _ = AppendMenuW(menu, drop_top_flags, drop_menu as usize, drop_top_w.as_ptr());
            }
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        let show_w = to_wide_null("Show Window");
        let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW_WINDOW as usize, show_w.as_ptr());

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        let start_flags = if !snapshot.connected {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let start_w = to_wide_null("Start Daemon");
        let _ = AppendMenuW(
            menu,
            start_flags,
            CMD_START_DAEMON as usize,
            start_w.as_ptr(),
        );
        let stop_flags = if snapshot.connected {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let stop_w = to_wide_null("Stop Daemon");
        let _ = AppendMenuW(menu, stop_flags, CMD_STOP_DAEMON as usize, stop_w.as_ptr());

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        let quit_w = to_wide_null("Quit");
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, quit_w.as_ptr());

        let mut pt: POINT = std::mem::zeroed();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as u32;
        let _ = DestroyMenu(menu);

        let cmd = match chosen {
            CMD_RETURN_HOME => Some(GuiCommand::ReturnHome),
            CMD_ACCEPT_PAIRING => Some(GuiCommand::AcceptPairing),
            CMD_SHOW_WINDOW => Some(GuiCommand::ShowWindow),
            CMD_START_DAEMON => Some(GuiCommand::StartDaemon),
            CMD_STOP_DAEMON => Some(GuiCommand::StopDaemon),
            CMD_HUD_SHOW_ALL => Some(GuiCommand::SetAllPinnedHudsVisible(true)),
            CMD_HUD_HIDE_ALL => Some(GuiCommand::SetAllPinnedHudsVisible(false)),
            CMD_REF_PIN_CLIPBOARD => Some(GuiCommand::RefBoard(RefBoardAction::PinClipboard)),
            CMD_REF_PICK_FILES => Some(GuiCommand::RefBoard(RefBoardAction::PickFiles)),
            CMD_REF_PICK_FOLDER => Some(GuiCommand::RefBoard(RefBoardAction::PickFolder)),
            CMD_REF_TOGGLE_ALL => Some(GuiCommand::RefBoard(RefBoardAction::ToggleAll)),
            CMD_REF_CLEAR => Some(GuiCommand::RefBoard(RefBoardAction::Clear)),
            CMD_DROP_OPEN => Some(GuiCommand::Drop(DropAction::OpenZone)),
            CMD_DROP_PICK_SEND => Some(GuiCommand::Drop(DropAction::PickAndSend)),
            CMD_QUIT => Some(GuiCommand::Quit),
            id if id >= CMD_HUD_BASE => {
                let idx = (id - CMD_HUD_BASE) as usize;
                snapshot
                    .pinned_huds
                    .get(idx)
                    .map(|h| GuiCommand::TogglePinnedHud(h.id.clone()))
            }
            id if id >= CMD_PEER_BASE => {
                let idx = (id - CMD_PEER_BASE) as usize;
                online_peers
                    .get(idx)
                    .map(|p| GuiCommand::GoPeer(p.fingerprint.clone()))
            }
            _ => None,
        };

        if let Some(cmd) = cmd {
            let _ = shared.cmd_tx.send(cmd);
            (shared.on_action)();
        }
    }
}
