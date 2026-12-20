//! Pure MSI command-line construction, version comparison, and log parsing.
//!
//! Kept platform-independent so all installer logic is covered by unit tests
//! on every host.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// `msiexec` exit codes of interest.
pub const MSI_SUCCESS: u32 = 0;
pub const MSI_USER_EXIT: u32 = 1602;
pub const MSI_REBOOT_INITIATED: u32 = 1641;
pub const MSI_REBOOT_REQUIRED: u32 = 3010;

/// Optional installer features matching `packaging/wix/omniput.wxs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureSelection {
    pub clipboard: bool,
    pub gui: bool,
    pub overlay: bool,
    pub ref_board: bool,
    pub drop_mod: bool,
}

impl Default for FeatureSelection {
    fn default() -> Self {
        Self {
            clipboard: true,
            gui: true,
            overlay: false,
            ref_board: false,
            drop_mod: false,
        }
    }
}

impl FeatureSelection {
    /// Returns the `ADDLOCAL` feature list (always includes `Core`).
    pub fn addlocal_csv(self) -> String {
        let mut features = vec!["Core"];
        if self.clipboard {
            features.push("Clipboard");
        }
        if self.gui {
            features.push("Gui");
        }
        if self.overlay {
            features.push("Overlay");
        }
        if self.ref_board {
            features.push("Ref");
        }
        if self.drop_mod {
            features.push("Drop");
        }
        features.join(",")
    }

    /// Returns features present in `previously_installed` that are unchecked
    /// in `self`, formatted for MSI's `REMOVE` property.
    pub fn removed_csv(self, previously_installed: Self) -> Option<String> {
        let mut removed = Vec::new();
        if previously_installed.clipboard && !self.clipboard {
            removed.push("Clipboard");
        }
        if previously_installed.gui && !self.gui {
            removed.push("Gui");
        }
        if previously_installed.overlay && !self.overlay {
            removed.push("Overlay");
        }
        if previously_installed.ref_board && !self.ref_board {
            removed.push("Ref");
        }
        if previously_installed.drop_mod && !self.drop_mod {
            removed.push("Drop");
        }
        if removed.is_empty() {
            None
        } else {
            Some(removed.join(","))
        }
    }

    /// Detects which optional binaries exist inside `install_dir`.
    pub fn detect_from_dir(install_dir: &Path) -> Self {
        Self {
            clipboard: install_dir.join("omniput-clipboard.exe").is_file(),
            gui: install_dir.join("omniput-gui.exe").is_file(),
            overlay: install_dir.join("omniput-overlay.exe").is_file(),
            ref_board: install_dir.join("omniput-ref.exe").is_file(),
            drop_mod: install_dir.join("omniput-drop.exe").is_file(),
        }
    }
}

/// Snapshot of an existing omniput installation on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledState {
    pub version: Option<String>,
    pub product_code: Option<String>,
    pub install_dir: PathBuf,
    pub features: FeatureSelection,
}

/// Relationship between the bundled version and any existing installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    FreshInstall,
    SameVersion,
    Upgrade,
    Downgrade,
}

impl InstallMode {
    pub fn detect(installed: Option<&InstalledState>, bundled_version: &str) -> Self {
        let Some(state) = installed else {
            return Self::FreshInstall;
        };
        let Some(installed_ver) = state.version.as_deref() else {
            return Self::SameVersion;
        };
        match compare_versions(installed_ver, bundled_version) {
            Ordering::Less => Self::Upgrade,
            Ordering::Equal => Self::SameVersion,
            Ordering::Greater => Self::Downgrade,
        }
    }

    pub fn primary_label(self, selection_changed: bool) -> &'static str {
        match self {
            Self::FreshInstall => "Install",
            Self::Upgrade => "Update",
            Self::Downgrade => "Downgrade",
            Self::SameVersion => {
                if selection_changed {
                    "Apply Changes"
                } else {
                    "Repair"
                }
            }
        }
    }
}

/// Compares dotted numeric versions (`0.1.0`, `0.2.10`, etc.).
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches('v')
            .split(['.', '-'])
            .map_while(|part| part.parse::<u64>().ok())
            .collect()
    };
    let va = parse(a);
    let vb = parse(b);
    let len = va.len().max(vb.len());
    for i in 0..len {
        let lhs = va.get(i).copied().unwrap_or(0);
        let rhs = vb.get(i).copied().unwrap_or(0);
        match lhs.cmp(&rhs) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }
    Ordering::Equal
}

/// Operation requested by the user in the installer UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsiOperation {
    InstallOrUpgrade {
        features: FeatureSelection,
    },
    Modify {
        features: FeatureSelection,
        previous: FeatureSelection,
    },
    Repair,
    Uninstall {
        product_code: Option<String>,
    },
}

/// Quotes a Windows command-line argument according to `CommandLineToArgvW`.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Formats an MSI `PROPERTY=VALUE` token, quoting only the value when needed.
pub fn format_msi_property(name: &str, value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        format!("{name}={value}")
    } else {
        let escaped = value.replace('"', "\"\"");
        format!("{name}=\"{escaped}\"")
    }
}

/// Builds the full `msiexec.exe` parameter string for `operation`.
pub fn build_msiexec_parameters(
    operation: &MsiOperation,
    msi_path: &Path,
    log_path: &Path,
    install_user: Option<&str>,
) -> String {
    let msi_arg = quote_windows_arg(&msi_path.to_string_lossy());
    let log_arg = quote_windows_arg(&log_path.to_string_lossy());
    let mut parts = Vec::new();

    match operation {
        MsiOperation::InstallOrUpgrade { features } => {
            parts.push("/i".to_string());
            parts.push(msi_arg);
            parts.push("/qn".to_string());
            parts.push("/norestart".to_string());
            parts.push("/l*v".to_string());
            parts.push(log_arg);
            parts.push(format_msi_property("ADDLOCAL", &features.addlocal_csv()));
            if let Some(user) = install_user.filter(|u| !u.trim().is_empty()) {
                parts.push(format_msi_property("OMNIPUT_INSTALL_USER", user));
            }
        }
        MsiOperation::Modify { features, previous } => {
            parts.push("/i".to_string());
            parts.push(msi_arg);
            parts.push("/qn".to_string());
            parts.push("/norestart".to_string());
            parts.push("/l*v".to_string());
            parts.push(log_arg);
            parts.push(format_msi_property("ADDLOCAL", &features.addlocal_csv()));
            if let Some(removed) = features.removed_csv(*previous) {
                parts.push(format_msi_property("REMOVE", &removed));
            }
            if let Some(user) = install_user.filter(|u| !u.trim().is_empty()) {
                parts.push(format_msi_property("OMNIPUT_INSTALL_USER", user));
            }
        }
        MsiOperation::Repair => {
            parts.push("/fa".to_string());
            parts.push(msi_arg);
            parts.push("/qn".to_string());
            parts.push("/norestart".to_string());
            parts.push("/l*v".to_string());
            parts.push(log_arg);
            if let Some(user) = install_user.filter(|u| !u.trim().is_empty()) {
                parts.push(format_msi_property("OMNIPUT_INSTALL_USER", user));
            }
        }
        MsiOperation::Uninstall { product_code } => {
            parts.push("/x".to_string());
            let target = match product_code.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(code) => quote_windows_arg(code),
                None => msi_arg,
            };
            parts.push(target);
            parts.push("/qn".to_string());
            parts.push("/norestart".to_string());
            parts.push("/l*v".to_string());
            parts.push(log_arg);
        }
    }

    parts.join(" ")
}

/// Decodes an MSI log file (UTF-16 LE with or without BOM, or UTF-8) and
/// extracts the most useful diagnostic line when an installation fails.
pub fn extract_msi_error_summary(bytes: &[u8]) -> Option<String> {
    let text = decode_msi_log(bytes);
    // Prefer explicit `Error <num>:` or `WixQuietExec` failure lines.
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Error ")
            || trimmed.contains("WixQuietExec:")
                && (trimmed.contains("error") || trimmed.contains("failed"))
        {
            return Some(trimmed.to_string());
        }
    }
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains("Return value 3.") {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn decode_msi_log(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // Windows Installer often writes UTF-16 LE even without a BOM.
    if bytes.len() >= 4 && bytes[1] == 0 && bytes[3] == 0 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_features_select_clipboard_and_gui_only() {
        let defaults = FeatureSelection::default();
        assert_eq!(defaults.addlocal_csv(), "Core,Clipboard,Gui");
    }

    #[test]
    fn removed_csv_lists_only_unchecked_previously_installed_features() {
        let prev = FeatureSelection {
            clipboard: true,
            gui: true,
            overlay: true,
            ref_board: false,
            drop_mod: true,
        };
        let next = FeatureSelection {
            clipboard: true,
            gui: false,
            overlay: true,
            ref_board: true,
            drop_mod: false,
        };
        assert_eq!(next.removed_csv(prev).as_deref(), Some("Gui,Drop"));
        assert_eq!(prev.removed_csv(prev), None);
    }

    #[test]
    fn version_comparison_handles_multi_digit_segments() {
        assert_eq!(compare_versions("0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("0.1.0", "0.2.0"), Ordering::Less);
        assert_eq!(compare_versions("0.10.0", "0.2.0"), Ordering::Greater);
        assert_eq!(compare_versions("v0.1.2", "0.1.10"), Ordering::Less);
    }

    #[test]
    fn msiexec_parameters_quote_paths_and_user_with_spaces() {
        let params = build_msiexec_parameters(
            &MsiOperation::InstallOrUpgrade {
                features: FeatureSelection::default(),
            },
            Path::new(r"C:\Temp Dir\omniput.msi"),
            Path::new(r"C:\Temp Dir\install.log"),
            Some(r"MY-PC\John Doe"),
        );
        assert!(params.starts_with(r#"/i "C:\Temp Dir\omniput.msi" /qn /norestart /l*v "C:\Temp Dir\install.log""#));
        assert!(params.contains("ADDLOCAL=Core,Clipboard,Gui"));
        assert!(params.contains(r#"OMNIPUT_INSTALL_USER="MY-PC\John Doe""#));
    }

    #[test]
    fn modify_parameters_include_removed_features_only_when_needed() {
        let prev = FeatureSelection {
            clipboard: true,
            gui: true,
            overlay: true,
            ref_board: false,
            drop_mod: false,
        };
        let next = FeatureSelection {
            clipboard: true,
            gui: true,
            overlay: false,
            ref_board: true,
            drop_mod: false,
        };
        let params = build_msiexec_parameters(
            &MsiOperation::Modify {
                features: next,
                previous: prev,
            },
            Path::new(r"C:\Temp\omniput.msi"),
            Path::new(r"C:\Temp\install.log"),
            Some(r"PC\alice"),
        );
        assert!(params.contains("ADDLOCAL=Core,Clipboard,Gui,Ref"));
        assert!(params.contains("REMOVE=Overlay"));
        assert!(params.contains(r"OMNIPUT_INSTALL_USER=PC\alice"));
    }

    #[test]
    fn uninstall_prefers_product_code_when_known() {
        let params = build_msiexec_parameters(
            &MsiOperation::Uninstall {
                product_code: Some("{12345678-1234-1234-1234-1234567890AB}".to_string()),
            },
            Path::new(r"C:\Temp\omniput.msi"),
            Path::new(r"C:\Temp\uninstall.log"),
            None,
        );
        assert!(params.starts_with("/x {12345678-1234-1234-1234-1234567890AB} /qn"));
    }

    #[test]
    fn decodes_utf16_msi_error_line() {
        let log = "Action start 21:00:00: RegisterTasks.\r\nError 1722. There is a problem with this Windows Installer package.\r\n";
        let mut utf16 = vec![0xFFu8, 0xFE];
        for unit in log.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let summary = extract_msi_error_summary(&utf16).unwrap();
        assert!(summary.contains("Error 1722"));
    }
}
