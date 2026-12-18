//! `omniput-installer`: Slint + `origiri` Windows installer wizard that embeds
//! the headless WiX MSI and drives `msiexec` silently.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod i18n;
mod msi;
mod theme;
#[cfg(target_os = "windows")]
mod win;
mod wizard;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(target_os = "windows")]
use std::time::Instant;

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::i18n::{
    Language, action_summary_text, confirm_title_and_button, format_removed_components,
    format_selected_components, msi_stage_label, progress_heading, step_label, strings,
    welcome_title,
};
use crate::msi::{FeatureSelection, InstallMode, InstalledState, MsiOperation, MsiProgressStage};
use crate::wizard::{MaintenanceChoice, StepId, WizardState};

slint::include_modules!();

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_msi.rs"));
}

const BUNDLED_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewScenario {
    Fresh,
    Maintenance,
    Update,
    Downgrade,
    Error,
}

fn parse_preview_arg() -> Option<PreviewScenario> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = if arg == "--preview" {
            args.next()
        } else {
            arg.strip_prefix("--preview=").map(str::to_string)
        };
        if let Some(raw) = value {
            return Some(match raw.to_ascii_lowercase().as_str() {
                "maintenance" | "maint" => PreviewScenario::Maintenance,
                "update" | "upgrade" => PreviewScenario::Update,
                "downgrade" => PreviewScenario::Downgrade,
                "error" | "fail" => PreviewScenario::Error,
                _ => PreviewScenario::Fresh,
            });
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some(PreviewScenario::Fresh)
    }
    #[cfg(target_os = "windows")]
    {
        None
    }
}

#[derive(Debug, Clone)]
struct Outcome {
    ok: bool,
    title: String,
    detail: String,
    can_open_gui: bool,
}

struct AppState {
    lang: Language,
    preview: Option<PreviewScenario>,
    installed: Option<InstalledState>,
    wizard: WizardState,
    outcome: Option<Outcome>,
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

fn detect_installed(preview: Option<PreviewScenario>) -> (Option<InstalledState>, bool) {
    if let Some(kind) = preview {
        return match kind {
            PreviewScenario::Fresh | PreviewScenario::Error => (None, false),
            PreviewScenario::Maintenance => (
                Some(InstalledState {
                    version: Some(BUNDLED_VERSION.to_string()),
                    product_code: Some("{PREVIEW-PRODUCT-CODE}".to_string()),
                    install_dir: PathBuf::from(r"C:\Program Files\omniput"),
                    features: FeatureSelection {
                        clipboard: true,
                        gui: true,
                        overlay: true,
                        ref_board: false,
                        drop_mod: false,
                    },
                }),
                true,
            ),
            PreviewScenario::Update => (
                Some(InstalledState {
                    version: Some("0.0.9".to_string()),
                    product_code: Some("{PREVIOUS-PRODUCT-CODE}".to_string()),
                    install_dir: PathBuf::from(r"C:\Program Files\omniput"),
                    features: FeatureSelection::default(),
                }),
                false,
            ),
            PreviewScenario::Downgrade => (
                Some(InstalledState {
                    version: Some("0.2.0".to_string()),
                    product_code: Some("{NEWER-PRODUCT-CODE}".to_string()),
                    install_dir: PathBuf::from(r"C:\Program Files\omniput"),
                    features: FeatureSelection::default(),
                }),
                false,
            ),
        };
    }

    #[cfg(target_os = "windows")]
    {
        let installed = win::detect_installed_state();
        let same_pkg = installed
            .as_ref()
            .and_then(|s| s.product_code.as_deref())
            .is_some_and(|code| {
                embedded::EMBEDDED_PRODUCT_CODE
                    .is_some_and(|bundled| code.eq_ignore_ascii_case(bundled))
            });
        (installed, same_pkg)
    }
    #[cfg(not(target_os = "windows"))]
    {
        (None, false)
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

fn sync_ui(window: &InstallerWindow, app: &AppState) {
    let lang = app.lang;
    let s = strings(lang);
    let w = &app.wizard;
    let sel = read_selection(window);
    let installed_ver = app.installed.as_ref().and_then(|st| st.version.as_deref());
    let finished_ok = app.outcome.as_ref().is_some_and(|o| o.ok);

    // Chrome & localized labels
    window.set_txt_window_title(SharedString::from(s.window_title));
    window.set_txt_language_label(SharedString::from(s.language_label));
    window.set_txt_btn_cancel(SharedString::from(s.btn_cancel));
    window.set_txt_btn_back(SharedString::from(s.btn_back));
    window.set_language_code(SharedString::from(lang.as_code()));
    window.set_bundled_version(SharedString::from(BUNDLED_VERSION));

    let sidebar_status = match (lang, w.mode, installed_ver) {
        (Language::En, InstallMode::SameVersion, Some(v)) => format!("Installed v{v}"),
        (Language::Ja, InstallMode::SameVersion, Some(v)) => format!("インストール済み v{v}"),
        (Language::En, InstallMode::Upgrade | InstallMode::Downgrade, Some(v)) => {
            format!("v{v} -> v{BUNDLED_VERSION}")
        }
        (Language::Ja, InstallMode::Upgrade | InstallMode::Downgrade, Some(v)) => {
            format!("v{v} -> v{BUNDLED_VERSION}")
        }
        _ => String::new(),
    };
    window.set_sidebar_status(SharedString::from(sidebar_status));

    // Dynamic step sidebar
    let steps = w.steps();
    let step_count = steps.len();
    let current_idx = w.current_index();
    let step_rows: Vec<StepItem> = steps
        .iter()
        .enumerate()
        .map(|(idx, &step)| {
            let kind = match step {
                StepId::Progress => {
                    if w.is_uninstall() {
                        "destructive"
                    } else {
                        "action"
                    }
                }
                StepId::Finish => "finish",
                _ => "normal",
            };
            let state = if w.current == StepId::Finish && step == StepId::Finish {
                if finished_ok { "done" } else { "error" }
            } else if idx < current_idx {
                "done"
            } else if idx == current_idx {
                "active"
            } else {
                "pending"
            };
            StepItem {
                number: SharedString::from((idx + 1).to_string()),
                label: SharedString::from(step_label(
                    lang,
                    step,
                    w.mode,
                    w.maintenance,
                    w.same_package,
                )),
                kind: SharedString::from(kind),
                state: SharedString::from(state),
                is_first: idx == 0,
                has_next: idx + 1 < step_count,
                prev_connector_done: idx > 0 && idx <= current_idx,
                connector_done: idx < current_idx,
            }
        })
        .collect();
    window.set_steps(ModelRc::from(Rc::new(VecModel::from(step_rows))));

    // Shared page properties
    window.set_current_page(SharedString::from(w.current.as_page_id()));
    window.set_can_go_back(w.can_go_back(finished_ok));
    window.set_show_cancel(w.current != StepId::Finish);
    window.set_is_busy(w.current == StepId::Progress);

    let dir = app
        .installed
        .as_ref()
        .map(|st| st.install_dir.clone())
        .unwrap_or_else(default_install_dir);
    window.set_install_dir(SharedString::from(dir.to_string_lossy().as_ref()));

    // Welcome copy
    window.set_txt_label_install_folder(SharedString::from(s.label_install_folder));
    window.set_txt_label_license(SharedString::from(s.label_license));
    window.set_txt_license_value(SharedString::from(s.license_value));
    let welcome_body = match w.mode {
        InstallMode::FreshInstall => s.welcome_body_fresh,
        InstallMode::Upgrade => s.welcome_body_update,
        InstallMode::Downgrade => s.welcome_body_downgrade,
        InstallMode::SameVersion => s.welcome_body_reinstall,
    };
    window.set_welcome_body(SharedString::from(welcome_body));

    // Maintenance copy
    window.set_maintenance_choice(SharedString::from(w.maintenance.as_str()));
    window.set_txt_maint_change_title(SharedString::from(s.maint_change_title));
    window.set_txt_maint_change_desc(SharedString::from(s.maint_change_desc));
    window.set_txt_maint_repair_title(SharedString::from(s.maint_repair_title));
    window.set_txt_maint_repair_desc(SharedString::from(s.maint_repair_desc));
    window.set_txt_maint_uninstall_title(SharedString::from(s.maint_uninstall_title));
    window.set_txt_maint_uninstall_desc(SharedString::from(s.maint_uninstall_desc));

    // Components copy
    window.set_txt_comp_required(SharedString::from(s.comp_required));
    window.set_txt_comp_core_label(SharedString::from(s.comp_core_label));
    window.set_txt_comp_core_desc(SharedString::from(s.comp_core_desc));
    window.set_txt_comp_clipboard_label(SharedString::from(s.comp_clipboard_label));
    window.set_txt_comp_clipboard_desc(SharedString::from(s.comp_clipboard_desc));
    window.set_txt_comp_gui_label(SharedString::from(s.comp_gui_label));
    window.set_txt_comp_gui_desc(SharedString::from(s.comp_gui_desc));
    window.set_txt_comp_overlay_label(SharedString::from(s.comp_overlay_label));
    window.set_txt_comp_overlay_desc(SharedString::from(s.comp_overlay_desc));
    window.set_txt_comp_ref_label(SharedString::from(s.comp_ref_label));
    window.set_txt_comp_ref_desc(SharedString::from(s.comp_ref_desc));
    window.set_txt_comp_drop_label(SharedString::from(s.comp_drop_label));
    window.set_txt_comp_drop_desc(SharedString::from(s.comp_drop_desc));

    // Cancel dialog copy
    window.set_txt_cancel_dialog_title(SharedString::from(s.cancel_dialog_title));
    window.set_txt_cancel_dialog_message(SharedString::from(s.cancel_dialog_message));
    window.set_txt_cancel_dialog_confirm(SharedString::from(s.cancel_dialog_confirm));
    window.set_txt_cancel_dialog_keep(SharedString::from(s.cancel_dialog_keep));

    // Confirm copy
    window.set_txt_label_action(SharedString::from(s.label_action));
    window.set_txt_label_components(SharedString::from(s.label_components));
    window.set_txt_label_removing(SharedString::from(s.label_removing));
    window.set_is_uninstall_confirm(w.is_uninstall());
    window.set_txt_uninstall_remove_data_label(SharedString::from(s.uninstall_remove_data_label));
    window.set_txt_uninstall_remove_data_desc(SharedString::from(s.uninstall_remove_data_desc));
    window.set_confirm_action_text(SharedString::from(action_summary_text(
        lang,
        w.mode,
        w.same_package,
        w.maintenance,
        installed_ver,
        BUNDLED_VERSION,
    )));
    let show_components_summary = !w.is_uninstall()
        && !(w.mode == InstallMode::SameVersion
            && w.same_package
            && w.maintenance == MaintenanceChoice::Repair);
    window.set_confirm_components_text(SharedString::from(if show_components_summary {
        format_selected_components(lang, sel)
    } else {
        String::new()
    }));
    let removing_text = if w.is_change_flow() {
        let prev = app
            .installed
            .as_ref()
            .map(|st| st.features)
            .unwrap_or_default();
        format_removed_components(lang, prev, sel)
    } else {
        String::new()
    };
    window.set_confirm_removing_text(SharedString::from(removing_text));
    if w.is_uninstall() {
        window.set_confirm_note_primary(SharedString::from(s.note_uac_uninstall));
        let data_note = if window.get_opt_remove_user_data() {
            s.note_settings_removed
        } else {
            s.note_settings_kept
        };
        window.set_confirm_note_secondary(SharedString::from(data_note));
    } else {
        window.set_confirm_note_primary(SharedString::from(s.note_uac_autostart));
        window.set_confirm_note_secondary(SharedString::from(s.note_settings_kept));
    }

    // Progress & Finish copy
    window.set_progress_wait_note(SharedString::from(s.progress_wait_note));
    window.set_txt_finish_badge_ok(SharedString::from(s.finish_badge_ok));
    window.set_txt_finish_badge_err(SharedString::from(s.finish_badge_err));
    window.set_txt_finish_launch_label(SharedString::from(s.finish_launch_gui_label));
    window.set_txt_finish_launch_desc(SharedString::from(s.finish_launch_gui_desc));
    if let Some(out) = &app.outcome {
        window.set_finished_ok(out.ok);
        window.set_finish_title(SharedString::from(out.title.as_str()));
        window.set_finish_detail(SharedString::from(out.detail.as_str()));
        window.set_can_open_gui(out.can_open_gui);
    }

    // Page header + primary action button per step
    let (page_title, page_subtitle, primary_btn, primary_destructive) = match w.current {
        StepId::Welcome => (
            welcome_title(lang, w.mode, installed_ver, BUNDLED_VERSION),
            s.welcome_subtitle.to_string(),
            s.btn_next.to_string(),
            false,
        ),
        StepId::Maintenance => (
            s.maint_title.to_string(),
            s.maint_subtitle.to_string(),
            s.btn_next.to_string(),
            false,
        ),
        StepId::Components => (
            s.comp_title.to_string(),
            s.comp_subtitle.to_string(),
            s.btn_next.to_string(),
            false,
        ),
        StepId::Confirm => {
            let (title, btn, destructive) =
                confirm_title_and_button(lang, w.mode, w.same_package, w.maintenance);
            let sub = if w.is_uninstall() {
                s.confirm_subtitle_uninstall
            } else {
                s.confirm_subtitle_install
            };
            (title.to_string(), sub.to_string(), btn.to_string(), destructive)
        }
        StepId::Progress => (
            step_label(lang, StepId::Progress, w.mode, w.maintenance, w.same_package).to_string(),
            String::new(),
            s.btn_next.to_string(),
            false,
        ),
        StepId::Finish => {
            let btn = if finished_ok { s.btn_finish } else { s.btn_close };
            (
                step_label(lang, StepId::Finish, w.mode, w.maintenance, w.same_package).to_string(),
                String::new(),
                btn.to_string(),
                false,
            )
        }
    };

    window.set_page_title(SharedString::from(page_title));
    window.set_page_subtitle(SharedString::from(page_subtitle));
    window.set_txt_btn_primary(SharedString::from(primary_btn));
    window.set_primary_destructive(primary_destructive);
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

fn set_live_progress(
    weak: &slint::Weak<InstallerWindow>,
    detail: &str,
    fraction: Option<f32>,
) {
    let detail_owned = detail.to_string();
    let _ = weak.upgrade_in_event_loop(move |w| {
        w.set_progress_detail(SharedString::from(detail_owned));
        match fraction {
            Some(v) => {
                let clamped = v.clamp(0.0, 1.0);
                w.set_progress_indeterminate(false);
                w.set_progress_value(clamped);
                w.set_progress_percent_text(SharedString::from(format!(
                    "{}%",
                    (clamped * 100.0).round() as u32
                )));
            }
            None => {
                w.set_progress_indeterminate(true);
                w.set_progress_value(0.0);
                w.set_progress_percent_text(SharedString::from(""));
            }
        }
    });
}

fn simulate_preview_operation(
    preview: PreviewScenario,
    lang: Language,
    is_uninstall: bool,
    gui_selected: bool,
    remove_user_data: bool,
    weak: slint::Weak<InstallerWindow>,
) -> Outcome {
    let stages: &[MsiProgressStage] = if is_uninstall {
        &[
            MsiProgressStage::Preparing,
            MsiProgressStage::StoppingServices,
            MsiProgressStage::RemovingTasks,
            MsiProgressStage::RemovingOldFiles,
        ]
    } else {
        &[
            MsiProgressStage::Preparing,
            MsiProgressStage::CopyingFiles,
            MsiProgressStage::ConfiguringShortcuts,
            MsiProgressStage::ConfiguringFirewall,
            MsiProgressStage::RegisteringTasks,
        ]
    };

    for &stage in stages {
        set_live_progress(
            &weak,
            msi_stage_label(lang, stage),
            Some(stage.fraction(is_uninstall)),
        );
        std::thread::sleep(Duration::from_millis(320));
        if preview == PreviewScenario::Error && stage == MsiProgressStage::CopyingFiles {
            return match lang {
                Language::En => Outcome {
                    ok: false,
                    title: "Installation failed (preview error, code 1603).".to_string(),
                    detail: "Simulated MSI error for UI testing. Click Back to return to the confirmation screen.".to_string(),
                    can_open_gui: false,
                },
                Language::Ja => Outcome {
                    ok: false,
                    title: "インストールに失敗しました（プレビュー確認用エラー 1603）".to_string(),
                    detail: "UI 確認用の疑似エラーです。「戻る」で確認画面へ戻れます。".to_string(),
                    can_open_gui: false,
                },
            };
        }
    }

    if !is_uninstall {
        set_live_progress(&weak, strings(lang).progress_starting_daemon, Some(0.94));
        std::thread::sleep(Duration::from_millis(450));
    }
    set_live_progress(&weak, "", Some(1.0));

    match (lang, is_uninstall, remove_user_data) {
        (Language::En, true, false) => Outcome {
            ok: true,
            title: "omniput has been uninstalled (preview).".to_string(),
            detail: "Your settings and paired devices in %LOCALAPPDATA%\\omniput were kept.".to_string(),
            can_open_gui: false,
        },
        (Language::En, true, true) => Outcome {
            ok: true,
            title: "omniput has been uninstalled (preview).".to_string(),
            detail: "User settings, paired devices, and logs in %LOCALAPPDATA%\\omniput were also removed.".to_string(),
            can_open_gui: false,
        },
        (Language::Ja, true, false) => Outcome {
            ok: true,
            title: "omniput をアンインストールしました（プレビュー）".to_string(),
            detail: "%LOCALAPPDATA%\\omniput の設定とペアリング情報は保持されています。".to_string(),
            can_open_gui: false,
        },
        (Language::Ja, true, true) => Outcome {
            ok: true,
            title: "omniput をアンインストールしました（プレビュー）".to_string(),
            detail: "%LOCALAPPDATA%\\omniput の設定・ペアリング情報・ログも削除しました。".to_string(),
            can_open_gui: false,
        },
        (Language::En, false, _) => Outcome {
            ok: true,
            title: format!("omniput v{BUNDLED_VERSION} is installed (preview)."),
            detail: "omniput-daemon is running and registered for logon autostart.".to_string(),
            can_open_gui: gui_selected,
        },
        (Language::Ja, false, _) => Outcome {
            ok: true,
            title: format!("omniput v{BUNDLED_VERSION} のインストールが完了しました（プレビュー）"),
            detail: "omniput-daemon が起動し、ログオン時の自動起動タスクを登録しました。".to_string(),
            can_open_gui: gui_selected,
        },
    }
}

#[cfg(target_os = "windows")]
fn remove_windows_user_data_dir() -> Result<(), String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "LOCALAPPDATA environment variable is not set".to_string())?;
    let target = base.join("omniput");
    match std::fs::remove_dir_all(&target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("could not remove `{}`: {err}", target.display())),
    }
}

#[cfg(target_os = "windows")]
fn execute_real_operation(
    operation: MsiOperation,
    lang: Language,
    weak: slint::Weak<InstallerWindow>,
    gui_selected: bool,
    remove_user_data: bool,
) -> Outcome {
    use std::fs;

    use crate::msi::{
        MSI_REBOOT_INITIATED, MSI_REBOOT_REQUIRED, MSI_SUCCESS, MSI_USER_EXIT, WorkerArgs,
        WorkerEvent,
    };

    if embedded::EMBEDDED_MSI.is_empty() {
        return Outcome {
            ok: false,
            title: match lang {
                Language::En => "No installer package is embedded in this build.".to_string(),
                Language::Ja => "このビルドには MSI パッケージが埋め込まれていません。".to_string(),
            },
            detail: "Build with OMNIPUT_EMBEDDED_MSI pointing to omniput.msi.".to_string(),
            can_open_gui: false,
        };
    }

    let tmp_dir = std::env::temp_dir().join(format!("omniput-installer-{}", std::process::id()));
    if let Err(err) = fs::create_dir_all(&tmp_dir) {
        return Outcome {
            ok: false,
            title: match lang {
                Language::En => "Could not prepare temporary installer directory.".to_string(),
                Language::Ja => "一時フォルダの準備に失敗しました。".to_string(),
            },
            detail: err.to_string(),
            can_open_gui: false,
        };
    }
    let msi_path = tmp_dir.join("omniput.msi");

    if let Err(err) = fs::write(&msi_path, embedded::EMBEDDED_MSI) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Outcome {
            ok: false,
            title: match lang {
                Language::En => "Could not extract the embedded MSI package.".to_string(),
                Language::Ja => "内蔵 MSI パッケージの展開に失敗しました。".to_string(),
            },
            detail: err.to_string(),
            can_open_gui: false,
        };
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pipe_name = format!(
        r"\\.\pipe\omniput-installer-{}-{nonce}",
        std::process::id()
    );
    let install_user = win::current_user_sam_name();
    let worker_args =
        WorkerArgs::from_operation(pipe_name, msi_path, &operation, install_user);

    let is_uninstall = matches!(operation, MsiOperation::Uninstall { .. });
    set_live_progress(&weak, strings(lang).progress_waiting_uac, None);
    let mut current_detail = strings(lang).progress_waiting_uac.to_string();
    let mut current_frac: Option<f32> = None;

    let exec_res = win::run_elevated_worker(&worker_args, |ev| match ev {
        WorkerEvent::Stage(stage) => {
            current_detail = msi_stage_label(lang, stage).to_string();
            let frac = current_frac.or(Some(stage.fraction(is_uninstall)));
            set_live_progress(&weak, &current_detail, frac);
        }
        WorkerEvent::Progress(milli) => {
            let frac = f32::from(milli) / 1000.0;
            current_frac = Some(frac);
            set_live_progress(&weak, &current_detail, Some(frac));
        }
        WorkerEvent::Error(_) | WorkerEvent::Done(_) => {}
    });
    let _ = fs::remove_dir_all(&tmp_dir);

    match exec_res {
        Err(win::ElevateError::Cancelled) => Outcome {
            ok: false,
            title: match lang {
                Language::En => "Operation cancelled.".to_string(),
                Language::Ja => "キャンセルされました。".to_string(),
            },
            detail: match lang {
                Language::En => "Administrator approval was cancelled at the UAC prompt.".to_string(),
                Language::Ja => "管理者権限（UAC）の確認がキャンセルされました。".to_string(),
            },
            can_open_gui: false,
        },
        Err(win::ElevateError::Io(err)) => Outcome {
            ok: false,
            title: match lang {
                Language::En => "Failed to launch elevated installer worker.".to_string(),
                Language::Ja => "管理者権限でのインストーラー起動に失敗しました。".to_string(),
            },
            detail: err.to_string(),
            can_open_gui: false,
        },
        Ok((MSI_USER_EXIT, _)) => Outcome {
            ok: false,
            title: match lang {
                Language::En => "Operation cancelled.".to_string(),
                Language::Ja => "キャンセルされました。".to_string(),
            },
            detail: match lang {
                Language::En => "Windows Installer was cancelled before completing.".to_string(),
                Language::Ja => "Windows インストーラーの処理が途中でキャンセルされました。".to_string(),
            },
            can_open_gui: false,
        },
        Ok((code @ (MSI_SUCCESS | MSI_REBOOT_REQUIRED | MSI_REBOOT_INITIATED), _)) => {
            let needs_reboot = code != MSI_SUCCESS;
            if is_uninstall {
                let data_removal_err = if remove_user_data {
                    remove_windows_user_data_dir().err()
                } else {
                    None
                };
                let title = match lang {
                    Language::En => "omniput has been uninstalled.".to_string(),
                    Language::Ja => "omniput をアンインストールしました。".to_string(),
                };
                let detail = match (lang, needs_reboot, remove_user_data, data_removal_err) {
                    (Language::En, false, false, _) => {
                        "Your settings and paired devices in %LOCALAPPDATA%\\omniput were kept.".to_string()
                    }
                    (Language::En, true, false, _) => {
                        "Restart Windows to finish removing files in use. Your settings in %LOCALAPPDATA%\\omniput were kept.".to_string()
                    }
                    (Language::En, false, true, None) => {
                        "User settings, paired devices, and logs in %LOCALAPPDATA%\\omniput were also removed.".to_string()
                    }
                    (Language::En, true, true, None) => {
                        "User data in %LOCALAPPDATA%\\omniput was removed. Restart Windows to finish removing files in use.".to_string()
                    }
                    (Language::En, _, true, Some(err)) => {
                        format!("omniput was uninstalled, but user data could not be fully removed ({err}).")
                    }
                    (Language::Ja, false, false, _) => {
                        "%LOCALAPPDATA%\\omniput の設定とペアリング情報は残されています。".to_string()
                    }
                    (Language::Ja, true, false, _) => {
                        "使用中ファイルの削除を完了するため Windows を再起動してください。%LOCALAPPDATA%\\omniput の設定は残されています。".to_string()
                    }
                    (Language::Ja, false, true, None) => {
                        "%LOCALAPPDATA%\\omniput の設定・ペアリング情報・ログも削除しました。".to_string()
                    }
                    (Language::Ja, true, true, None) => {
                        "%LOCALAPPDATA%\\omniput のデータも削除しました。使用中ファイルの削除を完了するため Windows を再起動してください。".to_string()
                    }
                    (Language::Ja, _, true, Some(err)) => {
                        format!("本体はアンインストールされましたが、ユーザーデータの削除に失敗しました（{err}）。")
                    }
                };
                return Outcome {
                    ok: true,
                    title,
                    detail,
                    can_open_gui: false,
                };
            }

            set_live_progress(&weak, strings(lang).progress_starting_daemon, Some(0.94));
            let daemon_name = wait_for_daemon_ipc(Duration::from_secs(6));
            set_live_progress(&weak, "", Some(1.0));
            let detail = match (lang, daemon_name, needs_reboot) {
                (Language::En, Some(name), false) => {
                    format!("omniput-daemon (`{name}`) is running and registered for logon autostart.")
                }
                (Language::En, Some(name), true) => {
                    format!("omniput-daemon (`{name}`) is running. Restart Windows to finish replacing files in use.")
                }
                (Language::En, None, true) => {
                    "Restart Windows to finish replacing files and start omniput automatically.".to_string()
                }
                (Language::En, None, false) => {
                    "Files and autostart tasks were installed, but omniput-daemon did not answer IPC yet. Check Task Scheduler or %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log.".to_string()
                }
                (Language::Ja, Some(name), false) => {
                    format!("omniput-daemon（{name}）が起動し、ログオン時の自動起動タスクを登録しました。")
                }
                (Language::Ja, Some(name), true) => {
                    format!("omniput-daemon（{name}）は起動しています。使用中ファイルの置換を完了するため Windows を再起動してください。")
                }
                (Language::Ja, None, true) => {
                    "ファイルの置換と自動起動を完了するため Windows を再起動してください。".to_string()
                }
                (Language::Ja, None, false) => {
                    "ファイルと自動起動タスクの登録は完了しましたが、omniput-daemon からの IPC 応答を確認できませんでした。タスクスケジューラーまたは %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log を確認してください。".to_string()
                }
            };
            let title = match lang {
                Language::En => format!("omniput v{BUNDLED_VERSION} is installed."),
                Language::Ja => format!("omniput v{BUNDLED_VERSION} のセットアップが完了しました。"),
            };
            Outcome {
                ok: true,
                title,
                detail,
                can_open_gui: gui_selected,
            }
        }
        Ok((code, err_msg)) => {
            let detail = err_msg
                .unwrap_or_else(|| format!("Windows Installer exited with code {code}."));
            let title = match lang {
                Language::En => format!("Operation failed (code {code})."),
                Language::Ja => format!("処理に失敗しました（コード {code}）"),
            };
            Outcome {
                ok: false,
                title,
                detail,
                can_open_gui: false,
            }
        }
    }
}

struct WorkerRequest {
    operation: MsiOperation,
    lang: Language,
    preview: Option<PreviewScenario>,
    heading: &'static str,
    gui_selected: bool,
    remove_user_data: bool,
}

fn start_worker(
    window: &InstallerWindow,
    state_cell: &Arc<Mutex<AppState>>,
    req: WorkerRequest,
) {
    window.set_progress_heading(SharedString::from(req.heading));
    window.set_progress_detail(SharedString::from(strings(req.lang).progress_waiting_uac));
    window.set_progress_indeterminate(true);
    window.set_progress_value(0.0);
    window.set_progress_percent_text(SharedString::from(""));
    let weak = window.as_weak();
    let state_cell = Arc::clone(state_cell);
    let is_uninstall = matches!(req.operation, MsiOperation::Uninstall { .. });

    std::thread::spawn(move || {
        let outcome = if let Some(kind) = req.preview {
            simulate_preview_operation(
                kind,
                req.lang,
                is_uninstall,
                req.gui_selected,
                req.remove_user_data,
                weak.clone(),
            )
        } else {
            #[cfg(target_os = "windows")]
            {
                execute_real_operation(
                    req.operation,
                    req.lang,
                    weak.clone(),
                    req.gui_selected,
                    req.remove_user_data,
                )
            }
            #[cfg(not(target_os = "windows"))]
            {
                simulate_preview_operation(
                    PreviewScenario::Fresh,
                    req.lang,
                    is_uninstall,
                    req.gui_selected,
                    req.remove_user_data,
                    weak.clone(),
                )
            }
        };

        let _ = weak.upgrade_in_event_loop(move |w| {
            if let Ok(mut guard) = state_cell.lock() {
                guard.outcome = Some(outcome);
                guard.wizard.current = StepId::Finish;
                sync_ui(&w, &guard);
            }
        });
    });
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(target_os = "windows")]
    if let Some(worker_args) = crate::msi::WorkerArgs::parse_from_args(std::env::args()) {
        let rc = win::run_msi_worker(&worker_args);
        std::process::exit(rc as i32);
    }

    let preview = parse_preview_arg();
    let (installed, same_pkg) = detect_installed(preview);
    let mode = InstallMode::detect(installed.as_ref(), BUNDLED_VERSION);
    let initial_sel = installed.as_ref().map(|s| s.features).unwrap_or_default();

    let window = InstallerWindow::new()?;
    theme::apply_system(&window);
    let _theme_watch = theme::follow_system(&window);

    let initial_app = AppState {
        lang: Language::detect_system(),
        preview,
        installed,
        wizard: WizardState::new(mode, same_pkg),
        outcome: None,
    };

    let lang_items = vec![
        ToggleItem {
            id: SharedString::from("en"),
            label: SharedString::from("English"),
            icon: slint::Image::default(),
            has_icon: false,
        },
        ToggleItem {
            id: SharedString::from("ja"),
            label: SharedString::from("日本語"),
            icon: slint::Image::default(),
            has_icon: false,
        },
    ];
    window.set_language_items(ModelRc::from(Rc::new(VecModel::from(lang_items))));

    apply_selection(&window, initial_sel);
    sync_ui(&window, &initial_app);

    let state_cell = Arc::new(Mutex::new(initial_app));

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_set_language(move |code| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut guard) = state.lock()
            {
                guard.lang = Language::from_code(code.as_str());
                sync_ui(&w, &guard);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_set_maintenance_choice(move |choice| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut guard) = state.lock()
            {
                guard.wizard.maintenance = MaintenanceChoice::from_str_id(choice.as_str());
                sync_ui(&w, &guard);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_remove_user_data_toggled(move || {
            if let Some(w) = weak.upgrade()
                && let Ok(guard) = state.lock()
            {
                sync_ui(&w, &guard);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_go_back(move || {
            if let Some(w) = weak.upgrade()
                && let Ok(mut guard) = state.lock()
            {
                let finished_ok = guard.outcome.as_ref().is_some_and(|o| o.ok);
                guard.wizard.go_back(finished_ok);
                sync_ui(&w, &guard);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_go_next(move || {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let launch_info = {
                let Ok(mut guard) = state.lock() else {
                    return;
                };
                if guard.wizard.current == StepId::Finish {
                    let should_open_gui = guard.outcome.as_ref().is_some_and(|o| o.ok && o.can_open_gui)
                        && w.get_launch_gui_on_finish()
                        && guard.preview.is_none();
                    let dir = guard
                        .installed
                        .as_ref()
                        .map(|s| s.install_dir.clone())
                        .unwrap_or_else(default_install_dir);
                    drop(guard);
                    if should_open_gui {
                        #[cfg(target_os = "windows")]
                        let _ = win::launch_gui(&dir);
                        #[cfg(not(target_os = "windows"))]
                        let _ = dir;
                    }
                    let _ = w.hide();
                    return;
                }

                let start_progress = guard.wizard.advance();
                let info = if start_progress {
                    let sel = read_selection(&w);
                    let op = guard.wizard.to_operation(sel, guard.installed.as_ref());
                    let heading = progress_heading(
                        guard.lang,
                        guard.wizard.mode,
                        guard.wizard.same_package,
                        guard.wizard.maintenance,
                    );
                    let gui_sel = sel.gui && !guard.wizard.is_uninstall();
                    let remove_data = guard.wizard.is_uninstall() && w.get_opt_remove_user_data();
                    Some(WorkerRequest {
                        operation: op,
                        lang: guard.lang,
                        preview: guard.preview,
                        heading,
                        gui_selected: gui_sel,
                        remove_user_data: remove_data,
                    })
                } else {
                    None
                };
                sync_ui(&w, &guard);
                info
            };

            if let Some(req) = launch_info {
                start_worker(&w, &state, req);
            }
        });
    }

    {
        let weak = window.as_weak();
        window.on_confirm_exit(move || {
            if let Some(w) = weak.upgrade()
                && !w.get_is_busy()
            {
                let _ = w.hide();
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.window().on_close_requested(move || {
            let Some(w) = weak.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            if w.get_is_busy() {
                return CloseRequestResponse::KeepWindowShown;
            }
            let is_finish = state
                .lock()
                .ok()
                .is_some_and(|g| g.wizard.current == StepId::Finish);
            if is_finish {
                CloseRequestResponse::HideWindow
            } else {
                w.invoke_show_cancel_confirm();
                CloseRequestResponse::KeepWindowShown
            }
        });
    }

    window.run()
}
