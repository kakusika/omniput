//! Bilingual (English / Japanese) string table for `omniput-installer`.
//!
//! All user-facing copy lives here so the first wizard screen can switch
//! languages immediately without rebuilding or restarting.

use crate::msi::{FeatureSelection, InstallMode, MsiProgressStage};
use crate::wizard::{MaintenanceChoice, StepId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    En,
    Ja,
}

impl Language {
    pub fn from_code(code: &str) -> Self {
        if code.eq_ignore_ascii_case("ja") {
            Self::Ja
        } else {
            Self::En
        }
    }

    pub const fn as_code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ja => "ja",
        }
    }

    /// Detects the initial UI language from the host OS locale.
    pub fn detect_system() -> Self {
        #[cfg(target_os = "windows")]
        {
            if crate::win::is_japanese_ui_language() {
                return Self::Ja;
            }
            Self::En
        }
        #[cfg(not(target_os = "windows"))]
        {
            for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
                if let Ok(val) = std::env::var(key)
                    && !val.trim().is_empty()
                {
                    if val.to_ascii_lowercase().starts_with("ja") {
                        return Self::Ja;
                    }
                    return Self::En;
                }
            }
            Self::En
        }
    }
}

pub struct Strings {
    pub window_title: &'static str,
    pub language_label: &'static str,
    pub btn_cancel: &'static str,
    pub btn_back: &'static str,
    pub btn_next: &'static str,
    pub btn_finish: &'static str,
    pub btn_close: &'static str,

    // Welcome
    pub welcome_subtitle: &'static str,
    pub welcome_body_fresh: &'static str,
    pub welcome_body_update: &'static str,
    pub welcome_body_downgrade: &'static str,
    pub welcome_body_reinstall: &'static str,
    pub label_install_folder: &'static str,
    pub label_license: &'static str,
    pub license_value: &'static str,

    // Maintenance
    pub maint_title: &'static str,
    pub maint_subtitle: &'static str,
    pub maint_change_title: &'static str,
    pub maint_change_desc: &'static str,
    pub maint_repair_title: &'static str,
    pub maint_repair_desc: &'static str,
    pub maint_uninstall_title: &'static str,
    pub maint_uninstall_desc: &'static str,

    // Components
    pub comp_title: &'static str,
    pub comp_subtitle: &'static str,
    pub comp_required: &'static str,
    pub comp_core_label: &'static str,
    pub comp_core_desc: &'static str,
    pub comp_clipboard_label: &'static str,
    pub comp_clipboard_desc: &'static str,
    pub comp_gui_label: &'static str,
    pub comp_gui_desc: &'static str,
    pub comp_overlay_label: &'static str,
    pub comp_overlay_desc: &'static str,
    pub comp_ref_label: &'static str,
    pub comp_ref_desc: &'static str,
    pub comp_drop_label: &'static str,
    pub comp_drop_desc: &'static str,

    // Confirm
    pub confirm_subtitle_install: &'static str,
    pub confirm_subtitle_uninstall: &'static str,
    pub label_action: &'static str,
    pub label_components: &'static str,
    pub label_removing: &'static str,
    pub note_uac_autostart: &'static str,
    pub note_uac_uninstall: &'static str,
    pub note_settings_kept: &'static str,
    pub note_settings_removed: &'static str,
    pub uninstall_remove_data_label: &'static str,
    pub uninstall_remove_data_desc: &'static str,

    // Cancel confirmation dialog
    pub cancel_dialog_title: &'static str,
    pub cancel_dialog_message: &'static str,
    pub cancel_dialog_confirm: &'static str,
    pub cancel_dialog_keep: &'static str,

    // Progress
    pub progress_wait_note: &'static str,
    pub progress_waiting_uac: &'static str,
    pub progress_starting_daemon: &'static str,

    // Finish
    pub finish_badge_ok: &'static str,
    pub finish_badge_err: &'static str,
    pub finish_launch_gui_label: &'static str,
    pub finish_launch_gui_desc: &'static str,
}

pub fn strings(lang: Language) -> &'static Strings {
    match lang {
        Language::En => &EN,
        Language::Ja => &JA,
    }
}

static EN: Strings = Strings {
    window_title: "omniput Setup",
    language_label: "Installer language",
    btn_cancel: "Cancel",
    btn_back: "Back",
    btn_next: "Next",
    btn_finish: "Finish",
    btn_close: "Close",

    welcome_subtitle: "Share keyboard, mouse, clipboard, and files across PCs.",
    welcome_body_fresh: "This wizard will install omniput on your PC, configure Windows Firewall for local network sharing, and register logon autostart tasks for your account.",
    welcome_body_update: "A newer version of omniput is ready to install. Your settings, paired devices, and previous component selections will be preserved.",
    welcome_body_downgrade: "This installer is older than the currently installed version. Continuing will replace the installed binaries while keeping your settings and paired devices.",
    welcome_body_reinstall: "This build of omniput will replace the existing installation while keeping your settings and paired devices.",
    label_install_folder: "Install folder",
    label_license: "License",
    license_value: "GPL-3.0-or-later (LICENSE is installed in the program folder)",

    maint_title: "Modify, repair, or remove omniput",
    maint_subtitle: "Choose what you want to do with the existing installation.",
    maint_change_title: "Change components",
    maint_change_desc: "Add or remove optional modules such as Clipboard, Tray & Settings, Overlay, Ref, or Drop.",
    maint_repair_title: "Repair installation",
    maint_repair_desc: "Reinstall program files, firewall rules, and logon autostart tasks.",
    maint_uninstall_title: "Uninstall omniput",
    maint_uninstall_desc: "Remove omniput from this PC. Settings and paired devices in %LOCALAPPDATA%\\omniput are kept.",

    comp_title: "Choose components",
    comp_subtitle: "Select the optional modules to install alongside the omniput daemon.",
    comp_required: "Required",
    comp_core_label: "Core (Daemon & CLI)",
    comp_core_desc: "Input sharing daemon, firewall rules, and command-line tool",
    comp_clipboard_label: "Clipboard Sharing",
    comp_clipboard_desc: "Sync text and images between paired PCs",
    comp_gui_label: "Tray & Settings",
    comp_gui_desc: "System tray icon, Start Menu shortcut, and settings window",
    comp_overlay_label: "Radial Menu Overlay",
    comp_overlay_desc: "Radial and grid shortcut menus opened with a hotkey",
    comp_ref_label: "Reference Image Pinboard",
    comp_ref_desc: "Floating reference images pinned above other windows",
    comp_drop_label: "File Drop",
    comp_drop_desc: "Send files to another PC by dragging to a screen edge",

    confirm_subtitle_install: "Review your choices below before starting.",
    confirm_subtitle_uninstall: "Review what will be removed before continuing.",
    label_action: "Action",
    label_components: "Components",
    label_removing: "Removing",
    note_uac_autostart: "Windows will prompt for administrator permission (UAC). Selected services will start immediately and at logon.",
    note_uac_uninstall: "Windows will prompt for administrator permission (UAC) to stop services and remove installed files.",
    note_settings_kept: "Your settings and paired devices in %LOCALAPPDATA%\\omniput will be preserved.",
    note_settings_removed: "%LOCALAPPDATA%\\omniput (settings, paired devices, and logs) will be permanently deleted.",
    uninstall_remove_data_label: "Remove user settings and paired devices",
    uninstall_remove_data_desc: "Permanently delete %LOCALAPPDATA%\\omniput (config, trust store, and logs)",

    cancel_dialog_title: "Exit omniput Setup?",
    cancel_dialog_message: "Setup has not finished yet. Are you sure you want to exit?",
    cancel_dialog_confirm: "Exit Setup",
    cancel_dialog_keep: "Continue",

    progress_wait_note: "This may take a moment. Please keep this window open until it finishes.",
    progress_waiting_uac: "Waiting for administrator permission (UAC)...",
    progress_starting_daemon: "Verifying omniput-daemon startup...",

    finish_badge_ok: "Completed",
    finish_badge_err: "Failed",
    finish_launch_gui_label: "Open omniput when finished",
    finish_launch_gui_desc: "Launch the omniput settings window after closing this wizard",
};

static JA: Strings = Strings {
    window_title: "omniput セットアップ",
    language_label: "インストーラーの表示言語",
    btn_cancel: "キャンセル",
    btn_back: "戻る",
    btn_next: "次へ",
    btn_finish: "完了",
    btn_close: "閉じる",

    welcome_subtitle: "PC 間でキーボード・マウス・クリップボード・ファイルを共有します。",
    welcome_body_fresh: "このウィザードでは、omniput をインストールし、ローカルネットワーク共有用のファイアウォール規則とログオン時の自動起動タスクを登録します。",
    welcome_body_update: "新しいバージョンの omniput をインストールします。設定・ペアリング情報・前回のコンポーネント選択はそのまま引き継がれます。",
    welcome_body_downgrade: "現在インストールされているバージョンより古いインストーラーです。続行すると設定やペアリング情報を残したまま置き換えます。",
    welcome_body_reinstall: "既存のインストールをこのビルドで置き換えます。設定やペアリング情報はそのまま保持されます。",
    label_install_folder: "インストール先",
    label_license: "ライセンス",
    license_value: "GPL-3.0-or-later（インストール先フォルダに LICENSE を配置します）",

    maint_title: "omniput の変更・修復・アンインストール",
    maint_subtitle: "既存のインストールに対して行う操作を選んでください。",
    maint_change_title: "コンポーネントの変更",
    maint_change_desc: "クリップボード・トレイと設定・Overlay・Ref・Drop などの機能を追加または削除します。",
    maint_repair_title: "インストールの修復",
    maint_repair_desc: "プログラムファイル・ファイアウォール規則・自動起動タスクを再登録します。",
    maint_uninstall_title: "アンインストール",
    maint_uninstall_desc: "この PC から omniput を削除します。%LOCALAPPDATA%\\omniput の設定とペアリング情報は残ります。",

    comp_title: "コンポーネントの選択",
    comp_subtitle: "デーモン本体と一緒にインストールする機能を選んでください。",
    comp_required: "必須",
    comp_core_label: "コア（デーモン & CLI）",
    comp_core_desc: "入力共有デーモン・ファイアウォール規則・コマンドラインツール",
    comp_clipboard_label: "クリップボード共有",
    comp_clipboard_desc: "ペアリングした PC 間でテキストや画像を同期します",
    comp_gui_label: "トレイ & 設定画面",
    comp_gui_desc: "タスクトレイアイコン・スタートメニュー項目・設定ウィンドウ",
    comp_overlay_label: "ラジアルメニュー (Overlay)",
    comp_overlay_desc: "ホットキーで開くラジアル／グリッドメニュー",
    comp_ref_label: "リファレンス画像ピンボード (Ref)",
    comp_ref_desc: "他ウィンドウの最前面に参考画像をピン留めします",
    comp_drop_label: "ファイルドロップ (Drop)",
    comp_drop_desc: "画面端へのドラッグ＆ドロップで別 PC にファイルを送ります",

    confirm_subtitle_install: "以下の内容で実行します。問題なければ開始してください。",
    confirm_subtitle_uninstall: "以下の内容で削除します。問題なければ開始してください。",
    label_action: "操作",
    label_components: "コンポーネント",
    label_removing: "削除する機能",
    note_uac_autostart: "開始時に管理者権限（UAC）の確認が表示されます。選択したサービスはすぐに起動し、次回ログオン時も自動起動します。",
    note_uac_uninstall: "サービス停止とファイル削除のため、管理者権限（UAC）の確認が表示されます。",
    note_settings_kept: "%LOCALAPPDATA%\\omniput の設定とペアリング情報は削除されずに残ります。",
    note_settings_removed: "%LOCALAPPDATA%\\omniput（設定・ペアリング情報・ログ）も完全に削除されます。",
    uninstall_remove_data_label: "設定とペアリング情報も削除する",
    uninstall_remove_data_desc: "%LOCALAPPDATA%\\omniput（設定・信頼済み PC・ログ）を完全に削除します",

    cancel_dialog_title: "セットアップを終了しますか？",
    cancel_dialog_message: "セットアップはまだ完了していません。終了してもよろしいですか？",
    cancel_dialog_confirm: "終了する",
    cancel_dialog_keep: "続ける",

    progress_wait_note: "環境によっては完了までしばらくかかる場合があります。ウィンドウを閉じずにお待ちください。",
    progress_waiting_uac: "管理者権限（UAC）の確認を待っています...",
    progress_starting_daemon: "omniput-daemon の起動を確認しています...",

    finish_badge_ok: "完了",
    finish_badge_err: "エラー",
    finish_launch_gui_label: "完了時に omniput を開く",
    finish_launch_gui_desc: "このウィザードを閉じたあと、omniput の設定ウィンドウを起動します",
};

pub fn step_label(lang: Language, step: StepId, mode: InstallMode, maint: MaintenanceChoice, same_pkg: bool) -> &'static str {
    match (lang, step) {
        (Language::En, StepId::Welcome) => "Welcome",
        (Language::Ja, StepId::Welcome) => "ようこそ",
        (Language::En, StepId::Maintenance) => "Maintenance",
        (Language::Ja, StepId::Maintenance) => "メンテナンス",
        (Language::En, StepId::Components) => "Components",
        (Language::Ja, StepId::Components) => "コンポーネント",
        (Language::En, StepId::Confirm) => "Confirm",
        (Language::Ja, StepId::Confirm) => "確認",
        (Language::En, StepId::Progress) => match (mode, same_pkg, maint) {
            (InstallMode::Upgrade, _, _) => "Update",
            (InstallMode::Downgrade, _, _) => "Downgrade",
            (InstallMode::SameVersion, true, MaintenanceChoice::Change) => "Apply",
            (InstallMode::SameVersion, true, MaintenanceChoice::Repair) => "Repair",
            (InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => "Uninstall",
            _ => "Install",
        },
        (Language::Ja, StepId::Progress) => match (mode, same_pkg, maint) {
            (InstallMode::Upgrade, _, _) => "アップデート実行",
            (InstallMode::Downgrade, _, _) => "ダウングレード実行",
            (InstallMode::SameVersion, true, MaintenanceChoice::Change) => "変更を適用",
            (InstallMode::SameVersion, true, MaintenanceChoice::Repair) => "修復を実行",
            (InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => "削除を実行",
            _ => "インストール実行",
        },
        (Language::En, StepId::Finish) => "Finish",
        (Language::Ja, StepId::Finish) => "完了",
    }
}

pub fn welcome_title(lang: Language, mode: InstallMode, installed_ver: Option<&str>, bundled_ver: &str) -> String {
    match (lang, mode) {
        (Language::En, InstallMode::FreshInstall) => format!("Install omniput v{bundled_ver}"),
        (Language::Ja, InstallMode::FreshInstall) => format!("omniput v{bundled_ver} のインストール"),
        (Language::En, InstallMode::Upgrade) => format!(
            "Update omniput (v{} -> v{bundled_ver})",
            installed_ver.unwrap_or("?")
        ),
        (Language::Ja, InstallMode::Upgrade) => format!(
            "omniput のアップデート (v{} -> v{bundled_ver})",
            installed_ver.unwrap_or("?")
        ),
        (Language::En, InstallMode::Downgrade) => format!(
            "Downgrade omniput (v{} -> v{bundled_ver})",
            installed_ver.unwrap_or("?")
        ),
        (Language::Ja, InstallMode::Downgrade) => format!(
            "omniput のダウングレード (v{} -> v{bundled_ver})",
            installed_ver.unwrap_or("?")
        ),
        (Language::En, InstallMode::SameVersion) => format!("Reinstall omniput v{bundled_ver}"),
        (Language::Ja, InstallMode::SameVersion) => format!("omniput v{bundled_ver} の再インストール"),
    }
}

pub fn confirm_title_and_button(
    lang: Language,
    mode: InstallMode,
    same_pkg: bool,
    maint: MaintenanceChoice,
) -> (&'static str, &'static str, bool) {
    match (lang, mode, same_pkg, maint) {
        (Language::En, InstallMode::FreshInstall, _, _) => ("Ready to install", "Install", false),
        (Language::Ja, InstallMode::FreshInstall, _, _) => ("インストールの確認", "インストール", false),
        (Language::En, InstallMode::Upgrade, _, _) => ("Ready to update", "Update", false),
        (Language::Ja, InstallMode::Upgrade, _, _) => ("アップデートの確認", "アップデート", false),
        (Language::En, InstallMode::Downgrade, _, _) => ("Ready to downgrade", "Downgrade", false),
        (Language::Ja, InstallMode::Downgrade, _, _) => ("ダウングレードの確認", "ダウングレード", false),
        (Language::En, InstallMode::SameVersion, false, _) => ("Ready to reinstall", "Reinstall", false),
        (Language::Ja, InstallMode::SameVersion, false, _) => ("再インストールの確認", "再インストール", false),
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Change) => ("Ready to apply changes", "Apply", false),
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Change) => ("変更内容の確認", "変更を適用", false),
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Repair) => ("Ready to repair", "Repair", false),
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Repair) => ("修復の確認", "修復を開始", false),
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => ("Ready to uninstall", "Uninstall", true),
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => ("アンインストールの確認", "アンインストール", true),
    }
}

pub fn action_summary_text(
    lang: Language,
    mode: InstallMode,
    same_pkg: bool,
    maint: MaintenanceChoice,
    installed_ver: Option<&str>,
    bundled_ver: &str,
) -> String {
    match (lang, mode, same_pkg, maint) {
        (Language::En, InstallMode::FreshInstall, _, _) => format!("Install omniput v{bundled_ver}"),
        (Language::Ja, InstallMode::FreshInstall, _, _) => format!("omniput v{bundled_ver} を新規インストール"),
        (Language::En, InstallMode::Upgrade, _, _) => format!(
            "Update omniput v{} -> v{bundled_ver}",
            installed_ver.unwrap_or("?")
        ),
        (Language::Ja, InstallMode::Upgrade, _, _) => format!(
            "omniput を v{} から v{bundled_ver} へアップデート",
            installed_ver.unwrap_or("?")
        ),
        (Language::En, InstallMode::Downgrade, _, _) => format!(
            "Downgrade omniput v{} -> v{bundled_ver}",
            installed_ver.unwrap_or("?")
        ),
        (Language::Ja, InstallMode::Downgrade, _, _) => format!(
            "omniput を v{} から v{bundled_ver} へダウングレード",
            installed_ver.unwrap_or("?")
        ),
        (Language::En, InstallMode::SameVersion, false, _) => format!("Reinstall omniput v{bundled_ver}"),
        (Language::Ja, InstallMode::SameVersion, false, _) => format!("omniput v{bundled_ver} を再インストール"),
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Change) => format!("Change installed components of omniput v{bundled_ver}"),
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Change) => format!("omniput v{bundled_ver} のコンポーネント構成を変更"),
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Repair) => format!("Repair omniput v{bundled_ver} files and tasks"),
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Repair) => format!("omniput v{bundled_ver} のファイルとタスクを修復"),
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => format!("Uninstall omniput v{bundled_ver}"),
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => format!("omniput v{bundled_ver} をアンインストール"),
    }
}

pub fn progress_heading(
    lang: Language,
    mode: InstallMode,
    same_pkg: bool,
    maint: MaintenanceChoice,
) -> &'static str {
    match (lang, mode, same_pkg, maint) {
        (Language::En, InstallMode::Upgrade, _, _) => "Updating omniput...",
        (Language::Ja, InstallMode::Upgrade, _, _) => "omniput をアップデートしています...",
        (Language::En, InstallMode::Downgrade, _, _) => "Downgrading omniput...",
        (Language::Ja, InstallMode::Downgrade, _, _) => "omniput をダウングレードしています...",
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Change) => "Applying component changes...",
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Change) => "コンポーネントの変更を適用しています...",
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Repair) => "Repairing omniput...",
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Repair) => "omniput を修復しています...",
        (Language::En, InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => "Uninstalling omniput...",
        (Language::Ja, InstallMode::SameVersion, true, MaintenanceChoice::Uninstall) => "omniput をアンインストールしています...",
        (Language::En, _, _, _) => "Installing omniput...",
        (Language::Ja, _, _, _) => "omniput をインストールしています...",
    }
}

pub fn msi_stage_label(lang: Language, stage: MsiProgressStage) -> &'static str {
    match (lang, stage) {
        (Language::En, MsiProgressStage::Preparing) => "Preparing Windows Installer...",
        (Language::Ja, MsiProgressStage::Preparing) => "インストールの準備をしています...",
        (Language::En, MsiProgressStage::StoppingServices) => "Stopping running omniput services...",
        (Language::Ja, MsiProgressStage::StoppingServices) => "実行中の omniput サービスを停止しています...",
        (Language::En, MsiProgressStage::RemovingOldFiles) => "Removing previous program files...",
        (Language::Ja, MsiProgressStage::RemovingOldFiles) => "古いプログラムファイルを削除しています...",
        (Language::En, MsiProgressStage::CopyingFiles) => "Copying program files...",
        (Language::Ja, MsiProgressStage::CopyingFiles) => "プログラムファイルをコピーしています...",
        (Language::En, MsiProgressStage::ConfiguringShortcuts) => "Creating shortcuts and registry entries...",
        (Language::Ja, MsiProgressStage::ConfiguringShortcuts) => "ショートカットと設定情報を登録しています...",
        (Language::En, MsiProgressStage::ConfiguringFirewall) => "Configuring Windows Firewall rules...",
        (Language::Ja, MsiProgressStage::ConfiguringFirewall) => "Windows ファイアウォールを設定しています...",
        (Language::En, MsiProgressStage::RegisteringTasks) => "Registering and starting logon tasks...",
        (Language::Ja, MsiProgressStage::RegisteringTasks) => "自動起動タスクを登録・起動しています...",
        (Language::En, MsiProgressStage::RemovingTasks) => "Removing logon autostart tasks...",
        (Language::Ja, MsiProgressStage::RemovingTasks) => "自動起動タスクを削除しています...",
    }
}

pub fn format_selected_components(lang: Language, sel: FeatureSelection) -> String {
    let s = strings(lang);
    let mut list = vec![s.comp_core_label];
    if sel.clipboard {
        list.push(s.comp_clipboard_label);
    }
    if sel.gui {
        list.push(s.comp_gui_label);
    }
    if sel.overlay {
        list.push(s.comp_overlay_label);
    }
    if sel.ref_board {
        list.push(s.comp_ref_label);
    }
    if sel.drop_mod {
        list.push(s.comp_drop_label);
    }
    let sep = match lang {
        Language::En => ", ",
        Language::Ja => " / ",
    };
    list.join(sep)
}

pub fn format_removed_components(
    lang: Language,
    prev: FeatureSelection,
    next: FeatureSelection,
) -> String {
    let s = strings(lang);
    let mut list = Vec::new();
    if prev.clipboard && !next.clipboard {
        list.push(s.comp_clipboard_label);
    }
    if prev.gui && !next.gui {
        list.push(s.comp_gui_label);
    }
    if prev.overlay && !next.overlay {
        list.push(s.comp_overlay_label);
    }
    if prev.ref_board && !next.ref_board {
        list.push(s.comp_ref_label);
    }
    if prev.drop_mod && !next.drop_mod {
        list.push(s.comp_drop_label);
    }
    let sep = match lang {
        Language::En => ", ",
        Language::Ja => " / ",
    };
    list.join(sep)
}
