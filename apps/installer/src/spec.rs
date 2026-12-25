//! Declarative [`InstallerSpec`] and [`MsiConfig`] for `omniput-installer`.

use std::path::PathBuf;

use origiri_installer::{
    Component, DataLocation, DataRole, Destination, Group, InstallerSpec, KnownFolder, Launch,
    License, Stage, Text, UserData,
};
use origiri_installer_msi::MsiConfig;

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
    let mut spec = InstallerSpec::new(
        "omniput",
        BUNDLED_VERSION,
        Destination::Fixed(default_install_dir()),
    );
    spec.license = License {
        short: "GPL-3.0-or-later".into(),
        detail: Text::en_ja(
            "GPL-3.0-or-later (LICENSE is installed in the program folder)",
            "GPL-3.0-or-later（インストール先フォルダーに LICENSE を配置します）",
        ),
    };
    spec.tagline = Text::en_ja(
        "Extend your OS input and UI - with optional LAN sharing across PCs.",
        "OS の入力・UI を拡張し、必要に応じて LAN 内の別 PC とも共有します。",
    );
    spec.welcome_note = Some(Text::en_ja(
        "This wizard will install omniput on your PC and register logon autostart tasks for your account. LAN sharing and Windows Firewall rules are optional and off by default.",
        "このウィザードでは、omniput をインストールし、ログオン時の自動起動タスクを登録します。LAN 共有とファイアウォール規則は任意オプションで、既定ではオフです。",
    ));
    spec.install_notes = vec![Text::en_ja(
        "Selected services start immediately and register for logon autostart.",
        "選択したサービスはすぐに起動し、次回ログオン時も自動起動します。",
    )];
    spec.uninstall_notes = vec![Text::en_ja(
        "Running logon autostart tasks are stopped and unregistered before files are removed.",
        "自動起動タスクを停止・解除してからインストール済みファイルを削除します。",
    )];

    spec.components.components = vec![
        Component::required(
            "core",
            Text::en_ja("Core (Daemon & CLI)", "コア（デーモン & CLI）"),
        )
        .described(Text::en_ja(
            "Local input remapping daemon and CLI (no network sockets or firewall rules).",
            "ローカル入力リマップデーモンと CLI（ネットワーク接続・ファイアウォール規則なし）。",
        )),
        Component::optional(
            "gui",
            Text::en_ja("Tray & Settings", "トレイ & 設定画面"),
            true,
        )
        .described(Text::en_ja(
            "System tray icon, Start Menu shortcut, and settings window.",
            "タスクトレイアイコン・スタートメニュー項目・設定ウィンドウ。",
        )),
        Component::optional(
            "overlay",
            Text::en_ja("Radial Menu Overlay", "ラジアルメニュー (Overlay)"),
            false,
        )
        .described(Text::en_ja(
            "Radial and grid shortcut menus opened with a hotkey.",
            "ホットキーで開くラジアル／グリッドメニュー。",
        )),
        Component::optional(
            "ref",
            Text::en_ja(
                "Reference Image Pinboard",
                "リファレンス画像ピンボード (Ref)",
            ),
            false,
        )
        .described(Text::en_ja(
            "Floating reference images pinned above other windows.",
            "他ウィンドウの最前面に参考画像をピン留めします。",
        )),
        Component::optional(
            "tablet",
            Text::en_ja("Tablet Bridge", "タブレット連携 (Tablet)"),
            false,
        )
        .described(Text::en_ja(
            "Tablet module registration and overlay bridge.",
            "タブレットモジュール登録とオーバーレイ連携を行います。",
        )),
        Component::optional(
            "lan_sharing",
            Text::en_ja("LAN Sharing", "LAN 共有"),
            false,
        )
        .described(Text::en_ja(
            "Network-capable daemon for sharing keyboard and mouse across PCs on your LAN.",
            "LAN 内の別 PC とキーボード・マウスを共有するネットワーク対応デーモン。",
        ))
        .in_group("lan")
        .noting(Text::en_ja(
            "LAN Sharing is enabled: Windows Firewall rules for private and domain networks (UDP 24950, 5353) will be registered.",
            "LAN 共有が有効です：プライベート／ドメインネットワーク向けのファイアウォール規則（UDP 24950, 5353）が登録されます。",
        )),
        Component::optional(
            "clipboard",
            Text::en_ja("Clipboard Sharing", "クリップボード共有"),
            false,
        )
        .described(Text::en_ja(
            "Sync text, HTML, and images between paired PCs.",
            "ペアリングした PC 間でテキスト・HTML・画像を同期します。",
        ))
        .requiring("lan_sharing")
        .in_group("lan"),
        Component::optional(
            "drop",
            Text::en_ja("File Drop", "ファイルドロップ (Drop)"),
            false,
        )
        .described(Text::en_ja(
            "Send files to another PC by dragging to a screen edge.",
            "画面端へのドラッグ＆ドロップで別 PC にファイルを送ります。",
        ))
        .requiring("lan_sharing")
        .in_group("lan"),
        Component::optional(
            "pen_driver",
            Text::en_ja("Pens of Other PCs", "別 PC のペンを受け取る"),
            false,
        )
        .described(Text::en_ja(
            "Virtual pen driver that lets the tablet of another PC draw here. Needs Windows 11.",
            "別 PC のペンタブレットでこの PC に描けるようにする仮想ペンドライバー。Windows 11 が必要です。",
        ))
        .requiring("tablet")
        .requiring("lan_sharing")
        .in_group("lan")
        .noting(Text::en_ja(
            "The pen driver is self-signed: its certificate will be added to the trusted certificates of this PC, and removed again with the driver.",
            "ペンドライバーは自己署名です：証明書がこの PC の信頼された証明書に追加され、ドライバーの削除時に取り除かれます。",
        )),
    ];
    spec.components.groups = vec![
        Group::new("lan", Text::en_ja("LAN Sharing", "LAN 共有"))
            .described(Text::en_ja(
                "Optional cross-PC sharing modules. Adds private/domain Windows Firewall rules when enabled.",
                "別 PC との共有モジュール群です。有効時のみプライベート／ドメイン向けのファイアウォール規則を追加します。",
            ))
            .badged(Text::en_ja("Network", "ネットワーク")),
    ];

    // `directories::ProjectDirs::from("", "", "omniput")` stores user config in
    // `%APPDATA%\omniput` (Roaming) and trust/state/logs in `%LOCALAPPDATA%\omniput` (Local).
    spec.user_data = Some(UserData::new(vec![
        DataLocation::new(
            KnownFolder::Roaming,
            "omniput",
            DataRole::Settings,
            Text::en_ja(
                "user configuration (config.ctmt)",
                "ユーザー設定（config.ctmt）",
            ),
        ),
        DataLocation::new(
            KnownFolder::Local,
            "omniput",
            DataRole::Settings,
            Text::en_ja(
                "paired devices, layout state, and logs",
                "ペアリング情報・レイアウト状態・ログ",
            ),
        ),
    ]));

    spec.launch = Some(Launch {
        exe_name: "omniput-gui.exe".into(),
        requires: Some("gui".into()),
        label: Text::en_ja("Open omniput when finished", "完了時に omniput を開く"),
        description: Text::en_ja(
            "Launch the omniput settings window after closing this wizard",
            "このウィザードを閉じたあと、omniput の設定ウィンドウを起動します",
        ),
    });

    spec.custom_actions = vec![
        ("StopTasks".into(), Stage::Stop),
        ("UnregisterTasks".into(), Stage::Remove),
        ("RegisterTasks".into(), Stage::Register),
        ("InstallPenDriver".into(), Stage::Configure),
        ("RemovePenDriver".into(), Stage::Remove),
        (
            "Wix4ExecFirewallExceptionsInstall_X64".into(),
            Stage::Configure,
        ),
        (
            "Wix4ExecFirewallExceptionsUninstall_X64".into(),
            Stage::Remove,
        ),
    ];

    spec
}

pub fn omniput_msi_config(
    msi_bytes: &'static [u8],
    bundled_product_code: Option<&str>,
) -> MsiConfig {
    MsiConfig::new("omniput.msi", r"SOFTWARE\omniput")
        .embedded(msi_bytes, bundled_product_code)
        .feature("core", "Core")
        .feature("gui", "Gui")
        .feature("overlay", "Overlay")
        .feature("ref", "Ref")
        .feature("tablet", "Tablet")
        .feature("lan_sharing", "LanSharing")
        .feature("clipboard", "Clipboard")
        .feature("drop", "Drop")
        .feature("pen_driver", "PenDriver")
        .install_user_property("OMNIPUT_INSTALL_USER")
        .pipe_prefix("omniput-installer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use origiri_installer::Plan;
    use origiri_installer::{DataPolicy, Selection};
    use origiri_installer_msi::{MsiOperation, translate_plan};

    #[test]
    fn spec_and_msi_config_are_valid_and_bijective() {
        let spec = omniput_spec();
        assert_eq!(spec.validate(), Ok(()));

        let msi = omniput_msi_config(&[], Some("{00000000-0000-0000-0000-000000000001}"));
        assert_eq!(msi.validate(&spec), Ok(()));
    }

    #[test]
    fn default_selection_is_local_only_and_cascades_lan_dependencies() {
        let spec = omniput_spec();
        let msi = omniput_msi_config(&[], None);
        let mut sel = Selection::defaults(&spec.components);

        let (op, _) = translate_plan(
            &msi,
            &Plan::Install {
                components: sel.clone(),
                destination: default_install_dir(),
            },
            None,
        );
        assert_eq!(
            op,
            MsiOperation::Install {
                addlocal: "Core,Gui".into(),
            }
        );

        sel.select(&spec.components, "clipboard");
        assert!(sel.contains("lan_sharing") && sel.contains("clipboard"));

        sel.select(&spec.components, "drop");
        sel.select(&spec.components, "pen_driver");
        assert!(sel.contains("tablet"));
        sel.deselect(&spec.components, "lan_sharing");
        assert!(
            !sel.contains("lan_sharing") && !sel.contains("clipboard") && !sel.contains("drop")
        );
        assert!(!sel.contains("pen_driver") && sel.contains("tablet"));
    }

    #[test]
    fn user_data_covers_both_roaming_and_local_app_data() {
        let spec = omniput_spec();
        let data = spec.user_data.as_ref().expect("user_data configured");
        assert_eq!(data.removed_by(DataPolicy::Keep).len(), 0);
        assert_eq!(data.removed_by(DataPolicy::Purge).len(), 2);
    }
}
