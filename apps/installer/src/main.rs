//! `omniput-installer`: Slint + `origiri` Windows installer that embeds the
//! headless WiX MSI and drives `msiexec` silently.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod msi;
mod theme;
#[cfg(target_os = "windows")]
mod win;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, SharedString, Timer, TimerMode};

use crate::msi::{FeatureSelection, InstallMode, InstalledState, MsiOperation};

slint::include_modules!();

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_msi.rs"));
}

const BUNDLED_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
struct Outcome {
    ok: bool,
    title: String,
    detail: String,
    can_open_gui: bool,
}

fn default_install_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("ProgramFiles")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
            .join("omniput")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from(r"C:\Program Files\omniput")
    }
}

fn detect_installed() -> Option<InstalledState> {
    #[cfg(target_os = "windows")]
    {
        win::detect_installed_state()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

fn read_selection(window: &InstallerWindow) -> FeatureSelection {
    FeatureSelection {
        clipboard: window.get_opt_clipboard(),
        gui: window.get_opt_gui(),
        overlay: window.get_opt_overlay(),
        ref_board: window.get_opt_ref(),
        drop_mod: window.get_opt_drop(),
    }
}

fn apply_selection(window: &InstallerWindow, sel: FeatureSelection) {
    window.set_opt_clipboard(sel.clipboard);
    window.set_opt_gui(sel.gui);
    window.set_opt_overlay(sel.overlay);
    window.set_opt_ref(sel.ref_board);
    window.set_opt_drop(sel.drop_mod);
}

fn is_same_package(installed: Option<&InstalledState>) -> bool {
    let Some(installed_code) = installed.and_then(|s| s.product_code.as_deref()) else {
        return false;
    };
    embedded::EMBEDDED_PRODUCT_CODE
        .is_some_and(|bundled| installed_code.eq_ignore_ascii_case(bundled))
}

fn sync_header_and_buttons(
    window: &InstallerWindow,
    installed: Option<&InstalledState>,
    mode: InstallMode,
) {
    let current_sel = read_selection(window);
    let changed = installed.is_some_and(|st| st.features != current_sel);
    let same_pkg = is_same_package(installed);

    let (badge_text, badge_variant) = match (mode, installed) {
        (InstallMode::FreshInstall, _) => ("Not Installed".to_string(), "neutral"),
        (InstallMode::SameVersion, Some(st)) => (
            match st.version.as_deref() {
                Some(v) => format!("Installed v{v}"),
                None => "Installed".to_string(),
            },
            "success",
        ),
        (InstallMode::Upgrade, Some(st)) => (
            format!(
                "Update from v{}",
                st.version.as_deref().unwrap_or("unknown")
            ),
            "success",
        ),
        (InstallMode::Downgrade, Some(st)) => (
            format!(
                "Downgrade from v{}",
                st.version.as_deref().unwrap_or("unknown")
            ),
            "neutral",
        ),
        _ => ("Not Installed".to_string(), "neutral"),
    };

    let primary_label = if mode == InstallMode::SameVersion && !same_pkg {
        "Reinstall"
    } else {
        mode.primary_label(changed)
    };

    window.set_bundled_version(SharedString::from(BUNDLED_VERSION));
    window.set_status_badge_text(SharedString::from(badge_text));
    window.set_status_badge_variant(SharedString::from(badge_variant));
    window.set_is_installed(installed.and_then(|s| s.product_code.as_ref()).is_some());
    window.set_can_repair(mode == InstallMode::SameVersion && same_pkg && changed);
    window.set_primary_label(SharedString::from(primary_label));
    let dir = installed
        .map(|s| s.install_dir.clone())
        .unwrap_or_else(default_install_dir);
    window.set_install_dir(SharedString::from(dir.to_string_lossy().as_ref()));
}

#[cfg(target_os = "windows")]
fn wait_for_daemon_ipc(timeout: Duration) -> Option<String> {
    let endpoint = omniput_ipc::default_ipc_endpoint().ok()?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut client) = omniput_ipc::IpcClient::connect(&endpoint)
            && let Ok(status) = client.status()
        {
            return Some(status.local_name);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

#[cfg(target_os = "windows")]
fn execute_operation(
    operation: MsiOperation,
    weak: slint::Weak<InstallerWindow>,
    gui_selected: bool,
) -> Outcome {
    use std::fs;

    use crate::msi::{
        MSI_REBOOT_INITIATED, MSI_REBOOT_REQUIRED, MSI_SUCCESS, MSI_USER_EXIT,
        build_msiexec_parameters, extract_msi_error_summary,
    };

    if embedded::EMBEDDED_MSI.is_empty() {
        return Outcome {
            ok: false,
            title: "No installer package is embedded in this build.".to_string(),
            detail: "Build with OMNIPUT_EMBEDDED_MSI pointing to omniput.msi.".to_string(),
            can_open_gui: false,
        };
    }

    let tmp_dir = std::env::temp_dir().join(format!("omniput-installer-{}", std::process::id()));
    if let Err(err) = fs::create_dir_all(&tmp_dir) {
        return Outcome {
            ok: false,
            title: "Could not prepare temporary installer directory.".to_string(),
            detail: err.to_string(),
            can_open_gui: false,
        };
    }
    let msi_path = tmp_dir.join("omniput.msi");
    let log_path = tmp_dir.join("msiexec.log");

    if let Err(err) = fs::write(&msi_path, embedded::EMBEDDED_MSI) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Outcome {
            ok: false,
            title: "Could not extract the embedded MSI package.".to_string(),
            detail: err.to_string(),
            can_open_gui: false,
        };
    }

    let install_user = win::current_user_sam_name();
    let params = build_msiexec_parameters(
        &operation,
        &msi_path,
        &log_path,
        install_user.as_deref(),
    );

    let is_uninstall = matches!(operation, MsiOperation::Uninstall { .. });
    let exec_res = win::run_elevated_msiexec(&params);
    let log_bytes = fs::read(&log_path).ok();
    let _ = fs::remove_dir_all(&tmp_dir);

    match exec_res {
        Err(win::ElevateError::Cancelled) => Outcome {
            ok: false,
            title: "Operation cancelled.".to_string(),
            detail: "Administrator approval was cancelled at the UAC prompt.".to_string(),
            can_open_gui: false,
        },
        Err(win::ElevateError::Io(err)) => Outcome {
            ok: false,
            title: "Failed to launch Windows Installer.".to_string(),
            detail: err.to_string(),
            can_open_gui: false,
        },
        Ok(MSI_USER_EXIT) => Outcome {
            ok: false,
            title: "Operation cancelled.".to_string(),
            detail: "Windows Installer was cancelled before completing.".to_string(),
            can_open_gui: false,
        },
        Ok(code @ (MSI_SUCCESS | MSI_REBOOT_REQUIRED | MSI_REBOOT_INITIATED)) => {
            let needs_reboot = code != MSI_SUCCESS;
            if is_uninstall {
                let detail = if needs_reboot {
                    "Restart Windows to finish removing files in use. Your settings in %LOCALAPPDATA%\\omniput were kept."
                } else {
                    "Your settings and paired devices in %LOCALAPPDATA%\\omniput were kept."
                };
                return Outcome {
                    ok: true,
                    title: "omniput has been uninstalled.".to_string(),
                    detail: detail.to_string(),
                    can_open_gui: false,
                };
            }

            let _ = weak.upgrade_in_event_loop(|w| {
                w.set_busy_text(SharedString::from("Starting omniput daemon..."));
            });
            let daemon_name = wait_for_daemon_ipc(Duration::from_secs(6));
            let detail = match (daemon_name, needs_reboot) {
                (Some(name), false) => {
                    format!("omniput-daemon (`{name}`) is running and registered for logon autostart.")
                }
                (Some(name), true) => {
                    format!("omniput-daemon (`{name}`) is running. Restart Windows to finish replacing files in use.")
                }
                (None, true) => {
                    "Restart Windows to finish replacing files and start omniput automatically.".to_string()
                }
                (None, false) => {
                    "Files and autostart tasks were installed, but omniput-daemon did not answer IPC yet. Check Task Scheduler or %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log.".to_string()
                }
            };
            Outcome {
                ok: true,
                title: format!("omniput v{BUNDLED_VERSION} is installed."),
                detail,
                can_open_gui: gui_selected,
            }
        }
        Ok(code) => {
            let detail = log_bytes
                .as_deref()
                .and_then(extract_msi_error_summary)
                .unwrap_or_else(|| format!("Windows Installer exited with code {code}."));
            Outcome {
                ok: false,
                title: format!("Installation failed (code {code})."),
                detail,
                can_open_gui: false,
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn execute_operation(
    _operation: MsiOperation,
    _weak: slint::Weak<InstallerWindow>,
    _gui_selected: bool,
) -> Outcome {
    Outcome {
        ok: false,
        title: "Windows-only installer preview.".to_string(),
        detail: "Running the installer modifies Windows services via msiexec.exe on Windows."
            .to_string(),
        can_open_gui: false,
    }
}

fn start_worker(
    window: &InstallerWindow,
    state_cell: &Arc<Mutex<Option<InstalledState>>>,
    operation: MsiOperation,
    busy_label: &'static str,
    gui_selected: bool,
) {
    window.set_busy(true);
    window.set_busy_text(SharedString::from(busy_label));
    window.set_feedback_title(SharedString::from(""));
    window.set_feedback_detail(SharedString::from(""));

    let weak = window.as_weak();
    let state_cell = Arc::clone(state_cell);
    std::thread::spawn(move || {
        let outcome = execute_operation(operation, weak.clone(), gui_selected);
        let refreshed = detect_installed();
        let mode = InstallMode::detect(refreshed.as_ref(), BUNDLED_VERSION);
        if let Ok(mut guard) = state_cell.lock() {
            *guard = refreshed.clone();
        }
        let _ = weak.upgrade_in_event_loop(move |w| {
            w.set_busy(false);
            w.set_busy_text(SharedString::from(""));
            w.set_finished(outcome.ok);
            w.set_finished_ok(outcome.ok);
            w.set_can_open_gui(outcome.can_open_gui);
            w.set_feedback_title(SharedString::from(outcome.title));
            w.set_feedback_detail(SharedString::from(outcome.detail));
            if let Some(st) = refreshed.as_ref() {
                apply_selection(&w, st.features);
            }
            sync_header_and_buttons(&w, refreshed.as_ref(), mode);
        });
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let window = InstallerWindow::new()?;
    theme::apply_system(&window);
    let _theme_watch = theme::follow_system(&window);

    let initial_installed = detect_installed();
    let initial_mode = InstallMode::detect(initial_installed.as_ref(), BUNDLED_VERSION);
    let initial_selection = initial_installed
        .as_ref()
        .map(|s| s.features)
        .unwrap_or_default();
    apply_selection(&window, initial_selection);
    sync_header_and_buttons(&window, initial_installed.as_ref(), initial_mode);

    let state_cell = Arc::new(Mutex::new(initial_installed));

    // Smooth indeterminate progress bar animation while `busy` is true.
    let pulse_timer = Timer::default();
    let pulse_weak = window.as_weak();
    let start_time = Instant::now();
    pulse_timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        if let Some(w) = pulse_weak.upgrade()
            && w.get_busy()
        {
            let secs = start_time.elapsed().as_secs_f32();
            // Triangle wave in [0, 1] over a 1.4s cycle.
            let phase = (secs / 1.4) % 1.0;
            let pos = if phase < 0.5 {
                phase * 2.0
            } else {
                (1.0 - phase) * 2.0
            };
            w.set_busy_pulse(pos);
        }
    });

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_selection_changed(move || {
            if let Some(w) = weak.upgrade()
                && let Ok(guard) = state.lock()
            {
                let mode = InstallMode::detect(guard.as_ref(), BUNDLED_VERSION);
                sync_header_and_buttons(&w, guard.as_ref(), mode);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_run_primary(move || {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let sel = read_selection(&w);
            let installed = state.lock().ok().and_then(|g| g.clone());
            let mode = InstallMode::detect(installed.as_ref(), BUNDLED_VERSION);
            let (op, label) = match (mode, installed.as_ref()) {
                (InstallMode::FreshInstall, _) => (
                    MsiOperation::InstallOrUpgrade { features: sel },
                    "Installing omniput...",
                ),
                (InstallMode::Upgrade, _) => (
                    MsiOperation::InstallOrUpgrade { features: sel },
                    "Updating omniput...",
                ),
                (InstallMode::Downgrade, _) => (
                    MsiOperation::InstallOrUpgrade { features: sel },
                    "Downgrading omniput...",
                ),
                (InstallMode::SameVersion, Some(st)) => {
                    if !is_same_package(Some(st)) {
                        (
                            MsiOperation::InstallOrUpgrade { features: sel },
                            "Reinstalling omniput...",
                        )
                    } else if st.features == sel {
                        (MsiOperation::Repair, "Repairing omniput...")
                    } else {
                        (
                            MsiOperation::Modify {
                                features: sel,
                                previous: st.features,
                            },
                            "Updating components...",
                        )
                    }
                }
                (InstallMode::SameVersion, None) => (
                    MsiOperation::InstallOrUpgrade { features: sel },
                    "Installing omniput...",
                ),
            };
            start_worker(&w, &state, op, label, sel.gui);
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_run_repair(move || {
            if let Some(w) = weak.upgrade() {
                let sel = read_selection(&w);
                start_worker(
                    &w,
                    &state,
                    MsiOperation::Repair,
                    "Repairing omniput...",
                    sel.gui,
                );
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_run_uninstall(move || {
            if let Some(w) = weak.upgrade() {
                let product_code = state
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().and_then(|s| s.product_code.clone()));
                start_worker(
                    &w,
                    &state,
                    MsiOperation::Uninstall { product_code },
                    "Uninstalling omniput...",
                    false,
                );
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_open_gui(move || {
            #[cfg(target_os = "windows")]
            {
                let dir = state
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| s.install_dir.clone()))
                    .unwrap_or_else(default_install_dir);
                let _ = win::launch_gui(&dir);
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = &state;
            }
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
        });
    }

    {
        let weak = window.as_weak();
        window.on_close_window(move || {
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
        });
    }

    window.run()
}
