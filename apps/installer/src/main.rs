//! `omniput-installer`: Slint + `origiri-installer` Windows installer wizard
//! that embeds the headless WiX MSI and drives Windows Installer via
//! `origiri-installer`'s External UI worker backend.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod spec;
mod theme;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(target_os = "windows")]
use std::time::Instant;

use origiri_installer::i18n::{
    action_summary_text, confirm_title_and_button, format_removed_features,
    format_selected_features, msi_stage_label, progress_heading, step_label, welcome_title,
};
use origiri_installer::{
    FeatureSelection, InstallMode, InstallOperation, InstalledState, InstallerBackend,
    InstallerSpec, InstallerStrings, Language, MaintenanceChoice, MsiProgressStage,
    PreviewBackend, PreviewScenario as BasePreviewScenario, ProgressEvent, StepId, WizardState,
};
#[cfg(target_os = "windows")]
use origiri_installer::{ExecuteResult, MsiBackend};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::spec::{
    BUNDLED_VERSION, STEP_FEATURES, default_install_dir, omniput_spec,
    toggle_feature_with_dependencies,
};

slint::include_modules!();

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_msi.rs"));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Fresh,
    Maintenance,
    Update,
    Downgrade,
    Error,
}

fn parse_preview_arg() -> Option<PreviewMode> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = if arg == "--preview" {
            args.next()
        } else {
            arg.strip_prefix("--preview=").map(str::to_string)
        };
        if let Some(raw) = value {
            return Some(match raw.to_ascii_lowercase().as_str() {
                "maintenance" | "maint" => PreviewMode::Maintenance,
                "update" | "upgrade" => PreviewMode::Update,
                "downgrade" => PreviewMode::Downgrade,
                "error" | "fail" => PreviewMode::Error,
                _ => PreviewMode::Fresh,
            });
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some(PreviewMode::Fresh)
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
    spec: InstallerSpec,
    lang: Language,
    preview: Option<PreviewMode>,
    installed: Option<InstalledState>,
    selection: FeatureSelection,
    wizard: WizardState,
    outcome: Option<Outcome>,
}

fn detect_installed(
    spec: &InstallerSpec,
    preview: Option<PreviewMode>,
) -> (Option<InstalledState>, bool) {
    if let Some(kind) = preview {
        return match kind {
            PreviewMode::Fresh | PreviewMode::Error => (None, false),
            PreviewMode::Maintenance => (
                Some(InstalledState {
                    version: Some(spec.version.clone()),
                    product_code: Some("{PREVIEW-PRODUCT-CODE}".to_string()),
                    install_dir: default_install_dir(),
                    features: FeatureSelection::from_ids(
                        ["gui", "overlay", "lan_sharing", "clipboard"],
                        &spec.features,
                    ),
                }),
                true,
            ),
            PreviewMode::Update => (
                PreviewBackend::new(BasePreviewScenario::Update).detect(spec),
                false,
            ),
            PreviewMode::Downgrade => (
                Some(InstalledState {
                    version: Some("0.2.0".to_string()),
                    product_code: Some("{NEWER-PRODUCT-CODE}".to_string()),
                    install_dir: default_install_dir(),
                    features: FeatureSelection::from_defaults(&spec.features),
                }),
                false,
            ),
        };
    }

    #[cfg(target_os = "windows")]
    {
        let installed = origiri_installer::backend::windows_msi::detect_installed_state(spec);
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

fn sync_ui(window: &InstallerWindow, app: &AppState) {
    let spec = &app.spec;
    let lang = app.lang;
    let s = InstallerStrings::for_spec(spec, lang);
    let w = &app.wizard;
    let installed_ver = app.installed.as_ref().and_then(|st| st.version.as_deref());
    let finished_ok = app.outcome.as_ref().is_some_and(|o| o.ok);

    // Chrome & sidebar brand
    window.set_txt_window_title(SharedString::from(s.window_title.as_str()));
    window.set_app_name(SharedString::from(spec.app_name.as_str()));
    window.set_version_badge(SharedString::from(format!("v{}", spec.version)));
    window.set_sidebar_footer(SharedString::from(spec.license_short.as_str()));
    window.set_txt_language_label(SharedString::from(s.language_label.as_str()));
    window.set_txt_btn_cancel(SharedString::from(s.btn_cancel.as_str()));
    window.set_txt_btn_back(SharedString::from(s.btn_back.as_str()));
    window.set_language_code(SharedString::from(lang.as_code()));

    let sidebar_status = match (lang, w.mode, installed_ver) {
        (Language::En, InstallMode::SameVersion, Some(v)) => format!("Installed v{v}"),
        (Language::Ja, InstallMode::SameVersion, Some(v)) => format!("インストール済み v{v}"),
        (_, InstallMode::Upgrade | InstallMode::Downgrade, Some(v)) => {
            format!("v{v} -> v{}", spec.version)
        }
        _ => String::new(),
    };
    window.set_sidebar_status(SharedString::from(sidebar_status));

    // Dynamic step sidebar via `WizardState::step_view_models`
    let step_rows: Vec<StepItem> = w
        .step_view_models(finished_ok, |step| {
            step_label(spec, lang, step, w.mode, w.maintenance, w.same_package)
        })
        .into_iter()
        .map(|vm| StepItem {
            number: SharedString::from(vm.number),
            label: SharedString::from(vm.label),
            kind: SharedString::from(vm.kind.as_str()),
            state: SharedString::from(vm.state.as_str()),
            is_first: vm.is_first,
            has_next: vm.has_next,
            prev_connector_done: vm.prev_connector_done,
            connector_done: vm.connector_done,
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
    let dir_str = dir.to_string_lossy().into_owned();
    window.set_install_dir(SharedString::from(dir_str.as_str()));

    // Welcome copy
    window.set_txt_label_install_folder(SharedString::from(s.label_install_folder.as_str()));
    window.set_txt_label_license(SharedString::from(s.label_license.as_str()));
    window.set_txt_license_value(SharedString::from(s.license_value.as_str()));
    let welcome_body = match w.mode {
        InstallMode::FreshInstall => s.welcome_body_fresh.as_str(),
        InstallMode::Upgrade => s.welcome_body_update.as_str(),
        InstallMode::Downgrade => s.welcome_body_downgrade.as_str(),
        InstallMode::SameVersion => s.welcome_body_reinstall.as_str(),
    };
    window.set_welcome_body(SharedString::from(welcome_body));

    // Maintenance copy
    window.set_show_maintenance_change(spec.has_change_steps());
    window.set_maintenance_choice(SharedString::from(w.maintenance.as_str()));
    window.set_txt_maint_change_title(SharedString::from(s.maint_change_title.as_str()));
    window.set_txt_maint_change_desc(SharedString::from(s.maint_change_desc.as_str()));
    window.set_txt_maint_repair_title(SharedString::from(s.maint_repair_title.as_str()));
    window.set_txt_maint_repair_desc(SharedString::from(s.maint_repair_desc.as_str()));
    window.set_txt_maint_uninstall_title(SharedString::from(s.maint_uninstall_title.as_str()));
    window.set_txt_maint_uninstall_desc(SharedString::from(s.maint_uninstall_desc.as_str()));

    // omniput custom Features page
    sync_features_page(window, lang, &app.selection);

    // Cancel dialog copy
    window.set_txt_cancel_dialog_title(SharedString::from(s.cancel_dialog_title.as_str()));
    window.set_txt_cancel_dialog_message(SharedString::from(s.cancel_dialog_message.as_str()));
    window.set_txt_cancel_dialog_confirm(SharedString::from(s.cancel_dialog_confirm.as_str()));
    window.set_txt_cancel_dialog_keep(SharedString::from(s.cancel_dialog_keep.as_str()));

    // Confirm summary rows (generic key-value model)
    window.set_show_remove_user_data(w.is_uninstall() && spec.user_data.is_some());
    window.set_txt_uninstall_remove_data_label(SharedString::from(
        s.uninstall_remove_data_label.as_str(),
    ));
    window.set_txt_uninstall_remove_data_desc(SharedString::from(
        s.uninstall_remove_data_desc.as_str(),
    ));
    let mut summary_rows = vec![
        SummaryItem {
            label: SharedString::from(s.label_action.as_str()),
            value: SharedString::from(action_summary_text(
                lang,
                &spec.app_name,
                w.mode,
                w.same_package,
                w.maintenance,
                installed_ver,
                &spec.version,
            )),
        },
        SummaryItem {
            label: SharedString::from(s.label_install_folder.as_str()),
            value: SharedString::from(dir_str.as_str()),
        },
    ];
    let show_features_summary = !w.is_uninstall()
        && !(w.mode == InstallMode::SameVersion
            && w.same_package
            && w.maintenance == MaintenanceChoice::Repair);
    if show_features_summary {
        let feat_label = match lang {
            Language::En => "Features",
            Language::Ja => "インストール機能",
        };
        summary_rows.push(SummaryItem {
            label: SharedString::from(feat_label),
            value: SharedString::from(format_selected_features(lang, spec, &app.selection)),
        });
    }
    if w.is_change_flow() {
        let prev = app
            .installed
            .as_ref()
            .map(|st| st.features.clone())
            .unwrap_or_else(|| FeatureSelection::from_defaults(&spec.features));
        let removing_text = format_removed_features(lang, spec, &prev, &app.selection);
        if !removing_text.is_empty() {
            let rem_label = match lang {
                Language::En => "Removing",
                Language::Ja => "削除する機能",
            };
            summary_rows.push(SummaryItem {
                label: SharedString::from(rem_label),
                value: SharedString::from(removing_text),
            });
        }
    }
    window.set_confirm_summary_rows(ModelRc::from(Rc::new(VecModel::from(summary_rows))));
    if w.is_uninstall() {
        window.set_confirm_note_primary(SharedString::from(s.note_uninstall_primary.as_str()));
        let data_note = if window.get_opt_remove_user_data() {
            s.note_data_removed.as_str()
        } else {
            s.note_data_kept.as_str()
        };
        window.set_confirm_note_secondary(SharedString::from(data_note));
    } else {
        window.set_confirm_note_primary(SharedString::from(s.note_install_primary.as_str()));
        let secondary_note = if app.selection.is_selected("lan_sharing") {
            match lang {
                Language::En => {
                    "LAN Sharing is enabled: Windows Firewall rules for private/domain networks will be configured."
                }
                Language::Ja => {
                    "LAN 共有が有効です：プライベート／ドメインネットワーク用のファイアウォール規則が登録されます。"
                }
            }
        } else {
            match lang {
                Language::En => {
                    "Local-only installation: no network binaries or Windows Firewall rules will be installed."
                }
                Language::Ja => {
                    "ローカル専用インストール：ネットワーク用バイナリやファイアウォール規則は一切インストールされません。"
                }
            }
        };
        window.set_confirm_note_secondary(SharedString::from(secondary_note));
    }

    // Progress & Finish copy
    window.set_progress_wait_note(SharedString::from(s.progress_wait_note.as_str()));
    window.set_txt_finish_badge_ok(SharedString::from(s.finish_badge_ok.as_str()));
    window.set_txt_finish_badge_err(SharedString::from(s.finish_badge_err.as_str()));
    window.set_txt_finish_launch_label(SharedString::from(s.finish_launch_label.as_str()));
    window.set_txt_finish_launch_desc(SharedString::from(s.finish_launch_desc.as_str()));
    if let Some(out) = &app.outcome {
        window.set_finished_ok(out.ok);
        window.set_finish_title(SharedString::from(out.title.as_str()));
        window.set_finish_detail(SharedString::from(out.detail.as_str()));
        window.set_show_launch_option(out.can_open_gui);
    }

    // Page header & primary button per step
    let (page_title, page_subtitle, primary_btn, primary_destructive) = match &w.current {
        StepId::Welcome => (
            welcome_title(lang, &spec.app_name, w.mode, installed_ver, &spec.version),
            s.welcome_subtitle.clone(),
            s.btn_next.clone(),
            false,
        ),
        StepId::Maintenance => (
            s.maint_title.clone(),
            s.maint_subtitle.clone(),
            s.btn_next.clone(),
            false,
        ),
        StepId::Custom(id) if id == STEP_FEATURES => match lang {
            Language::En => (
                "Choose features".to_string(),
                "Select local extensions and optional LAN sharing features to install.".to_string(),
                s.btn_next.clone(),
                false,
            ),
            Language::Ja => (
                "機能の選択".to_string(),
                "ローカル拡張機能と、必要に応じて LAN 共有機能を選んでください。".to_string(),
                s.btn_next.clone(),
                false,
            ),
        },
        StepId::Custom(id) => (
            id.clone(),
            String::new(),
            s.btn_next.clone(),
            false,
        ),
        StepId::Confirm => {
            let (title, btn, destructive) =
                confirm_title_and_button(lang, w.mode, w.same_package, w.maintenance);
            let sub = if w.is_uninstall() {
                s.confirm_subtitle_uninstall.clone()
            } else {
                s.confirm_subtitle_install.clone()
            };
            (title.to_string(), sub, btn.to_string(), destructive)
        }
        StepId::Progress => (
            step_label(
                spec,
                lang,
                &StepId::Progress,
                w.mode,
                w.maintenance,
                w.same_package,
            ),
            String::new(),
            s.btn_next.clone(),
            false,
        ),
        StepId::Finish => {
            let btn = if finished_ok {
                s.btn_finish.clone()
            } else {
                s.btn_close.clone()
            };
            (
                step_label(
                    spec,
                    lang,
                    &StepId::Finish,
                    w.mode,
                    w.maintenance,
                    w.same_package,
                ),
                String::new(),
                btn,
                false,
            )
        }
    };

    window.set_page_title(SharedString::from(page_title));
    window.set_page_subtitle(SharedString::from(page_subtitle));
    window.set_txt_btn_primary(SharedString::from(primary_btn));
    window.set_primary_destructive(primary_destructive);
}

fn sync_features_page(window: &InstallerWindow, lang: Language, selection: &FeatureSelection) {
    match lang {
        Language::En => {
            window.set_txt_feat_required(SharedString::from("Required"));
            window.set_txt_core_label(SharedString::from("Core (Daemon & CLI)"));
            window.set_txt_core_desc(SharedString::from(
                "Local input remapping daemon and CLI (no network sockets or firewall rules)",
            ));
            window.set_txt_gui_label(SharedString::from("Tray & Settings"));
            window.set_txt_gui_desc(SharedString::from(
                "System tray icon, Start Menu shortcut, and settings window",
            ));
            window.set_txt_overlay_label(SharedString::from("Radial Menu Overlay"));
            window.set_txt_overlay_desc(SharedString::from(
                "Radial and grid shortcut menus opened with a hotkey",
            ));
            window.set_txt_ref_label(SharedString::from("Reference Image Pinboard"));
            window.set_txt_ref_desc(SharedString::from(
                "Floating reference images pinned above other windows",
            ));
            window.set_txt_lan_title(SharedString::from("LAN Sharing"));
            window.set_txt_lan_badge(SharedString::from("Network"));
            window.set_txt_lan_desc(SharedString::from(
                "Share keyboard and mouse across PCs on your LAN. Adds private/domain Windows Firewall rules.",
            ));
            window.set_txt_clipboard_label(SharedString::from("Clipboard Sharing"));
            window.set_txt_clipboard_desc(SharedString::from(
                "Sync text and images between paired PCs",
            ));
            window.set_txt_drop_label(SharedString::from("File Drop"));
            window.set_txt_drop_desc(SharedString::from(
                "Send files to another PC by dragging to a screen edge",
            ));
        }
        Language::Ja => {
            window.set_txt_feat_required(SharedString::from("必須"));
            window.set_txt_core_label(SharedString::from("コア（デーモン & CLI）"));
            window.set_txt_core_desc(SharedString::from(
                "ローカル入力リマップデーモンと CLI（ネットワーク接続・ファイアウォール規則なし）",
            ));
            window.set_txt_gui_label(SharedString::from("トレイ & 設定画面"));
            window.set_txt_gui_desc(SharedString::from(
                "タスクトレイアイコン・スタートメニュー項目・設定ウィンドウ",
            ));
            window.set_txt_overlay_label(SharedString::from("ラジアルメニュー (Overlay)"));
            window.set_txt_overlay_desc(SharedString::from(
                "ホットキーで開くラジアル／グリッドメニュー",
            ));
            window.set_txt_ref_label(SharedString::from("リファレンス画像ピンボード (Ref)"));
            window.set_txt_ref_desc(SharedString::from(
                "他ウィンドウの最前面に参考画像をピン留めします",
            ));
            window.set_txt_lan_title(SharedString::from("LAN 共有"));
            window.set_txt_lan_badge(SharedString::from("ネットワーク"));
            window.set_txt_lan_desc(SharedString::from(
                "LAN 内の別 PC とキーボード・マウスを共有します。プライベート／ドメイン向けのファイアウォール規則を追加します。",
            ));
            window.set_txt_clipboard_label(SharedString::from("クリップボード共有"));
            window.set_txt_clipboard_desc(SharedString::from(
                "ペアリングした PC 間でテキストや画像を同期します",
            ));
            window.set_txt_drop_label(SharedString::from("ファイルドロップ (Drop)"));
            window.set_txt_drop_desc(SharedString::from(
                "画面端へのドラッグ＆ドロップで別 PC にファイルを送ります",
            ));
        }
    }

    window.set_opt_gui(selection.is_selected("gui"));
    window.set_opt_overlay(selection.is_selected("overlay"));
    window.set_opt_ref(selection.is_selected("ref"));
    window.set_opt_lan_sharing(selection.is_selected("lan_sharing"));
    window.set_opt_clipboard(selection.is_selected("clipboard"));
    window.set_opt_drop(selection.is_selected("drop"));
}

fn daemon_verify_label(lang: Language) -> &'static str {
    match lang {
        Language::En => "Verifying omniput-daemon startup...",
        Language::Ja => "omniput-daemon の起動を確認しています...",
    }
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
    req: &WorkerRequest,
    preview: PreviewMode,
    weak: slint::Weak<InstallerWindow>,
) -> Outcome {
    let spec = &req.spec;
    let operation = &req.operation;
    let install_dir = &req.install_dir;
    let lang = req.lang;
    let gui_selected = req.gui_selected;
    let remove_user_data = req.remove_user_data;
    let is_uninstall = matches!(operation, InstallOperation::Uninstall { .. });
    let mut hit_error = false;
    let mut current_detail = String::new();
    let backend = PreviewBackend {
        scenario: BasePreviewScenario::Fresh,
        step_delay: Duration::from_millis(280),
    };

    backend.execute(spec, operation, install_dir, &mut |ev| {
        if hit_error {
            return;
        }
        match ev {
            ProgressEvent::Stage(stage) => {
                current_detail = msi_stage_label(lang, &spec.app_name, stage);
                set_live_progress(&weak, &current_detail, Some(stage.fraction(is_uninstall)));
                if preview == PreviewMode::Error && stage == MsiProgressStage::CopyingFiles {
                    hit_error = true;
                }
            }
            ProgressEvent::Progress(frac) => {
                set_live_progress(&weak, &current_detail, Some(frac));
            }
            ProgressEvent::WaitingForElevation | ProgressEvent::Status(_) | ProgressEvent::Error(_) => {}
        }
    });

    if hit_error {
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

    if !is_uninstall {
        set_live_progress(&weak, daemon_verify_label(lang), Some(0.94));
        std::thread::sleep(Duration::from_millis(380));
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
fn execute_real_operation(
    req: &WorkerRequest,
    weak: slint::Weak<InstallerWindow>,
) -> Outcome {
    let spec = &req.spec;
    let operation = &req.operation;
    let install_dir = &req.install_dir;
    let lang = req.lang;
    let gui_selected = req.gui_selected;
    let remove_user_data = req.remove_user_data;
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

    let strings = InstallerStrings::for_spec(spec, lang);
    let is_uninstall = matches!(operation, InstallOperation::Uninstall { .. });
    let mut current_detail = strings.progress_waiting_uac.clone();
    let mut current_frac: Option<f32> = None;

    let backend = MsiBackend::new(embedded::EMBEDDED_MSI, "omniput.msi");
    let res = backend.execute(spec, operation, install_dir, &mut |ev| match ev {
        ProgressEvent::WaitingForElevation => {
            set_live_progress(&weak, &strings.progress_waiting_uac, None);
        }
        ProgressEvent::Stage(stage) => {
            current_detail = msi_stage_label(lang, &spec.app_name, stage);
            let frac = current_frac.or(Some(stage.fraction(is_uninstall)));
            set_live_progress(&weak, &current_detail, frac);
        }
        ProgressEvent::Progress(frac) => {
            current_frac = Some(frac);
            set_live_progress(&weak, &current_detail, Some(frac));
        }
        ProgressEvent::Status(msg) => {
            current_detail = msg;
            set_live_progress(&weak, &current_detail, current_frac);
        }
        ProgressEvent::Error(_) => {}
    });

    match res {
        ExecuteResult::Cancelled => Outcome {
            ok: false,
            title: match lang {
                Language::En => "Operation cancelled.".to_string(),
                Language::Ja => "キャンセルされました。".to_string(),
            },
            detail: match lang {
                Language::En => {
                    "Administrator approval or Windows Installer was cancelled before completing."
                        .to_string()
                }
                Language::Ja => {
                    "管理者権限（UAC）の確認またはインストーラーの処理がキャンセルされました。"
                        .to_string()
                }
            },
            can_open_gui: false,
        },
        ExecuteResult::Succeeded | ExecuteResult::SucceededRebootRequired => {
            let needs_reboot = matches!(res, ExecuteResult::SucceededRebootRequired);
            if is_uninstall {
                let data_removal_err = if remove_user_data
                    && let Some(data) = spec.user_data.as_ref()
                {
                    backend.remove_user_data(data).err().map(|e| e.to_string())
                } else {
                    None
                };
                let title = match lang {
                    Language::En => "omniput has been uninstalled.".to_string(),
                    Language::Ja => "omniput をアンインストールしました。".to_string(),
                };
                let detail = match (lang, needs_reboot, remove_user_data, data_removal_err) {
                    (Language::En, false, false, _) => {
                        "Your settings and paired devices in %LOCALAPPDATA%\\omniput were kept."
                            .to_string()
                    }
                    (Language::En, true, false, _) => {
                        "Restart Windows to finish removing files in use. Your settings in %LOCALAPPDATA%\\omniput were kept."
                            .to_string()
                    }
                    (Language::En, false, true, None) => {
                        "User settings, paired devices, and logs in %LOCALAPPDATA%\\omniput were also removed."
                            .to_string()
                    }
                    (Language::En, true, true, None) => {
                        "User data in %LOCALAPPDATA%\\omniput was removed. Restart Windows to finish removing files in use."
                            .to_string()
                    }
                    (Language::En, _, true, Some(err)) => format!(
                        "omniput was uninstalled, but user data could not be fully removed ({err})."
                    ),
                    (Language::Ja, false, false, _) => {
                        "%LOCALAPPDATA%\\omniput の設定とペアリング情報は残されています。"
                            .to_string()
                    }
                    (Language::Ja, true, false, _) => {
                        "使用中ファイルの削除を完了するため Windows を再起動してください。%LOCALAPPDATA%\\omniput の設定は残されています。"
                            .to_string()
                    }
                    (Language::Ja, false, true, None) => {
                        "%LOCALAPPDATA%\\omniput の設定・ペアリング情報・ログも削除しました。"
                            .to_string()
                    }
                    (Language::Ja, true, true, None) => {
                        "%LOCALAPPDATA%\\omniput のデータも削除しました。使用中ファイルの削除を完了するため Windows を再起動してください。"
                            .to_string()
                    }
                    (Language::Ja, _, true, Some(err)) => format!(
                        "本体はアンインストールされましたが、ユーザーデータの削除に失敗しました（{err}）。"
                    ),
                };
                return Outcome {
                    ok: true,
                    title,
                    detail,
                    can_open_gui: false,
                };
            }

            set_live_progress(&weak, daemon_verify_label(lang), Some(0.94));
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
                    "Restart Windows to finish replacing files and start omniput automatically."
                        .to_string()
                }
                (Language::En, None, false) => {
                    "Files and autostart tasks were installed, but omniput-daemon did not answer IPC yet. Check Task Scheduler or %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log."
                        .to_string()
                }
                (Language::Ja, Some(name), false) => {
                    format!("omniput-daemon（{name}）が起動し、ログオン時の自動起動タスクを登録しました。")
                }
                (Language::Ja, Some(name), true) => {
                    format!("omniput-daemon（{name}）は起動しています。使用中ファイルの置換を完了するため Windows を再起動してください。")
                }
                (Language::Ja, None, true) => {
                    "ファイルの置換と自動起動を完了するため Windows を再起動してください。"
                        .to_string()
                }
                (Language::Ja, None, false) => {
                    "ファイルと自動起動タスクの登録は完了しましたが、omniput-daemon からの IPC 応答を確認できませんでした。タスクスケジューラーまたは %LOCALAPPDATA%\\omniput\\logs\\omniput-daemon.log を確認してください。"
                        .to_string()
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
        ExecuteResult::Failed { exit_code, message } => {
            let detail = message.unwrap_or_else(|| match exit_code {
                Some(code) => format!("Windows Installer exited with code {code}."),
                None => "Installer execution failed.".to_string(),
            });
            let title = match (lang, exit_code) {
                (Language::En, Some(code)) => format!("Operation failed (code {code})."),
                (Language::Ja, Some(code)) => format!("処理に失敗しました（コード {code}）"),
                (Language::En, None) => "Operation failed.".to_string(),
                (Language::Ja, None) => "処理に失敗しました。".to_string(),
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
    spec: InstallerSpec,
    operation: InstallOperation,
    install_dir: PathBuf,
    lang: Language,
    preview: Option<PreviewMode>,
    heading: String,
    gui_selected: bool,
    remove_user_data: bool,
}

fn start_worker(
    window: &InstallerWindow,
    state_cell: &Arc<Mutex<AppState>>,
    req: WorkerRequest,
) {
    let strings = InstallerStrings::for_spec(&req.spec, req.lang);
    window.set_progress_heading(SharedString::from(req.heading.as_str()));
    window.set_progress_detail(SharedString::from(strings.progress_waiting_uac.as_str()));
    window.set_progress_indeterminate(true);
    window.set_progress_value(0.0);
    window.set_progress_percent_text(SharedString::from(""));
    let weak = window.as_weak();
    let state_cell = Arc::clone(state_cell);

    std::thread::spawn(move || {
        let outcome = if let Some(kind) = req.preview {
            simulate_preview_operation(&req, kind, weak.clone())
        } else {
            #[cfg(target_os = "windows")]
            {
                execute_real_operation(&req, weak.clone())
            }
            #[cfg(not(target_os = "windows"))]
            {
                simulate_preview_operation(&req, PreviewMode::Fresh, weak.clone())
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
    if let Some(rc) = origiri_installer::backend::windows_msi::maybe_run_worker_from_env() {
        std::process::exit(rc);
    }

    let spec = omniput_spec();
    let preview = parse_preview_arg();
    let (installed, same_pkg) = detect_installed(&spec, preview);
    let mode = InstallMode::detect(installed.as_ref(), &spec.version);
    let selection = installed
        .as_ref()
        .map(|s| s.features.clone())
        .unwrap_or_else(|| FeatureSelection::from_defaults(&spec.features));

    let window = InstallerWindow::new()?;
    theme::apply_system(&window);
    let _theme_watch = theme::follow_system(&window);

    let initial_app = AppState {
        wizard: WizardState::new(mode, same_pkg, spec.custom_steps.clone()),
        spec,
        lang: Language::detect_system(),
        preview,
        installed,
        selection,
        outcome: None,
    };

    let lang_items: Vec<ToggleItem> = Language::picker_items()
        .into_iter()
        .map(|(id, label)| ToggleItem {
            id: SharedString::from(id),
            label: SharedString::from(label),
            icon: slint::Image::default(),
            has_icon: false,
        })
        .collect();
    window.set_language_items(ModelRc::from(Rc::new(VecModel::from(lang_items))));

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
        window.on_feature_toggled(move |id, enabled| {
            if let Some(w) = weak.upgrade()
                && let Ok(mut guard) = state.lock()
            {
                let features = guard.spec.features.clone();
                toggle_feature_with_dependencies(
                    &mut guard.selection,
                    id.as_str(),
                    enabled,
                    &features,
                );
                sync_ui(&w, &guard);
            }
        });
    }

    {
        let weak = window.as_weak();
        let state = Arc::clone(&state_cell);
        window.on_remove_user_data_toggled(move |_| {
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
                    let should_open_gui =
                        guard.outcome.as_ref().is_some_and(|o| o.ok && o.can_open_gui)
                            && w.get_launch_on_finish()
                            && guard.preview.is_none();
                    let dir = guard
                        .installed
                        .as_ref()
                        .map(|s| s.install_dir.clone())
                        .unwrap_or_else(default_install_dir);
                    let launch_exe = guard.spec.launch.as_ref().map(|l| l.exe_name.clone());
                    drop(guard);
                    if should_open_gui
                        && let Some(exe) = launch_exe
                    {
                        #[cfg(target_os = "windows")]
                        let _ = origiri_installer::backend::windows_msi::launch_exe(&dir, &exe);
                        #[cfg(not(target_os = "windows"))]
                        let _ = (dir, exe);
                    }
                    let _ = w.hide();
                    return;
                }

                let start_progress = guard.wizard.advance();
                let info = if start_progress {
                    let op = guard.wizard.to_operation(
                        &guard.selection,
                        guard.installed.as_ref(),
                        &guard.spec.features,
                    );
                    let heading = progress_heading(
                        guard.lang,
                        &guard.spec.app_name,
                        guard.wizard.mode,
                        guard.wizard.same_package,
                        guard.wizard.maintenance,
                    );
                    let gui_sel =
                        guard.selection.is_selected("gui") && !guard.wizard.is_uninstall();
                    let remove_data = guard.wizard.is_uninstall() && w.get_opt_remove_user_data();
                    let install_dir = guard
                        .installed
                        .as_ref()
                        .map(|s| s.install_dir.clone())
                        .unwrap_or_else(default_install_dir);
                    Some(WorkerRequest {
                        spec: guard.spec.clone(),
                        operation: op,
                        install_dir,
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
                w.invoke_request_cancel();
                CloseRequestResponse::KeepWindowShown
            }
        });
    }

    window.run()
}
