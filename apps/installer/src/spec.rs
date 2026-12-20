//! Declarative `InstallerSpec` for `omniput-installer`.

use std::path::PathBuf;

use origiri_installer::{
    ComponentSpec, DestinationPolicy, InstallerSpec, LaunchSpec, LocalizedText, MsiSpec,
    UserDataSpec,
};

pub const BUNDLED_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn default_install_dir() -> PathBuf {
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

pub fn omniput_spec() -> InstallerSpec {
    InstallerSpec {
        app_name: "omniput".to_string(),
        version: BUNDLED_VERSION.to_string(),
        license_short: "GPL-3.0-or-later".to_string(),
        license_detail: LocalizedText::new(
            "GPL-3.0-or-later (LICENSE is installed in the program folder)",
            "GPL-3.0-or-later（インストール先フォルダに LICENSE を配置します）",
        ),
        tagline: LocalizedText::new(
            "Share keyboard, mouse, clipboard, and files across PCs.",
            "PC 間でキーボード・マウス・クリップボード・ファイルを共有します。",
        ),
        welcome_fresh_body: Some(LocalizedText::new(
            "This wizard will install omniput on your PC, configure Windows Firewall for local network sharing, and register logon autostart tasks for your account.",
            "このウィザードでは、omniput をインストールし、ローカルネットワーク共有用のファイアウォール規則とログオン時の自動起動タスクを登録します。",
        )),
        maintenance_change_desc: Some(LocalizedText::new(
            "Add or remove optional modules such as Clipboard, Tray & Settings, Overlay, Ref, or Drop.",
            "クリップボード・トレイと設定・Overlay・Ref・Drop などの機能を追加または削除します。",
        )),
        maintenance_repair_desc: Some(LocalizedText::new(
            "Reinstall program files, firewall rules, and logon autostart tasks.",
            "プログラムファイル・ファイアウォール規則・自動起動タスクを再登録します。",
        )),
        // Use origiri-installer's default Uninstall description so it reflects
        // the opt-in user-data removal choice on the Confirm step.
        maintenance_uninstall_desc: None,
        confirm_install_note: Some(LocalizedText::new(
            "Windows will prompt for administrator permission (UAC). Selected services will start immediately and at logon.",
            "開始時に管理者権限（UAC）の確認が表示されます。選択したサービスはすぐに起動し、次回ログオン時も自動起動します。",
        )),
        confirm_uninstall_note: Some(LocalizedText::new(
            "Windows will prompt for administrator permission (UAC) to stop services and remove installed files.",
            "サービス停止とファイル削除のため、管理者権限（UAC）の確認が表示されます。",
        )),
        destination: DestinationPolicy::Fixed(default_install_dir()),
        components: vec![
            ComponentSpec::required(
                "core",
                "Core",
                LocalizedText::new("Core (Daemon & CLI)", "コア（デーモン & CLI）"),
                LocalizedText::new(
                    "Input sharing daemon, firewall rules, and command-line tool",
                    "入力共有デーモン・ファイアウォール規則・コマンドラインツール",
                ),
            )
            .with_group(0),
            ComponentSpec::optional(
                "clipboard",
                "Clipboard",
                true,
                LocalizedText::new("Clipboard Sharing", "クリップボード共有"),
                LocalizedText::new(
                    "Sync text and images between paired PCs",
                    "ペアリングした PC 間でテキストや画像を同期します",
                ),
            )
            .with_group(1)
            .with_probe_binary("omniput-clipboard.exe"),
            ComponentSpec::optional(
                "gui",
                "Gui",
                true,
                LocalizedText::new("Tray & Settings", "トレイ & 設定画面"),
                LocalizedText::new(
                    "System tray icon, Start Menu shortcut, and settings window",
                    "タスクトレイアイコン・スタートメニュー項目・設定ウィンドウ",
                ),
            )
            .with_group(1)
            .with_probe_binary("omniput-gui.exe"),
            ComponentSpec::optional(
                "overlay",
                "Overlay",
                false,
                LocalizedText::new("Radial Menu Overlay", "ラジアルメニュー (Overlay)"),
                LocalizedText::new(
                    "Radial and grid shortcut menus opened with a hotkey",
                    "ホットキーで開くラジアル／グリッドメニュー",
                ),
            )
            .with_group(2)
            .with_probe_binary("omniput-overlay.exe"),
            ComponentSpec::optional(
                "ref",
                "Ref",
                false,
                LocalizedText::new("Reference Image Pinboard", "リファレンス画像ピンボード (Ref)"),
                LocalizedText::new(
                    "Floating reference images pinned above other windows",
                    "他ウィンドウの最前面に参考画像をピン留めします",
                ),
            )
            .with_group(2)
            .with_probe_binary("omniput-ref.exe"),
            ComponentSpec::optional(
                "drop",
                "Drop",
                false,
                LocalizedText::new("File Drop", "ファイルドロップ (Drop)"),
                LocalizedText::new(
                    "Send files to another PC by dragging to a screen edge",
                    "画面端へのドラッグ＆ドロップで別 PC にファイルを送ります",
                ),
            )
            .with_group(2)
            .with_probe_binary("omniput-drop.exe"),
        ],
        user_data: Some(UserDataSpec {
            display_path: r"%LOCALAPPDATA%\omniput".to_string(),
            env_var: "LOCALAPPDATA".to_string(),
            subdir: "omniput".to_string(),
            contents_summary: LocalizedText::new(
                "settings, paired devices, and logs",
                "設定・ペアリング情報・ログ",
            ),
        }),
        launch: Some(LaunchSpec {
            exe_name: "omniput-gui.exe".to_string(),
            required_component_id: Some("gui".to_string()),
            label: LocalizedText::new("Open omniput when finished", "完了時に omniput を開く"),
            description: LocalizedText::new(
                "Launch the omniput settings window after closing this wizard",
                "このウィザードを閉じたあと、omniput の設定ウィンドウを起動します",
            ),
        }),
        msi: Some(MsiSpec {
            registry_subkey: r"SOFTWARE\omniput".to_string(),
            probe_core_binary: "omniput-daemon.exe".to_string(),
            install_user_property: Some("OMNIPUT_INSTALL_USER".to_string()),
            pipe_prefix: "omniput-installer".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use origiri_installer::FeatureSelection;

    #[test]
    fn default_features_select_core_clipboard_and_gui() {
        let spec = omniput_spec();
        let sel = FeatureSelection::from_defaults(&spec.components);
        assert_eq!(sel.addlocal_csv(&spec.components), "Core,Clipboard,Gui");
    }

    #[test]
    fn uninstall_description_uses_opt_in_wording_not_stale_kept_text() {
        let spec = omniput_spec();
        let en = origiri_installer::InstallerStrings::for_spec(&spec, origiri_installer::Language::En);
        let ja = origiri_installer::InstallerStrings::for_spec(&spec, origiri_installer::Language::Ja);
        assert!(!en.maint_uninstall_desc.contains("are kept"));
        assert!(!ja.maint_uninstall_desc.contains("残ります"));
    }
}
