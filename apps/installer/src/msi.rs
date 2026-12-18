//! Pure MSI command-line construction, External UI progress parsing, and
//! worker IPC protocol.
//!
//! Kept platform-independent so all installer logic is covered by unit tests
//! on every host.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Standard Windows Installer return codes of interest.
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

/// High-level milestone observed from `INSTALLMESSAGE_ACTIONSTART`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsiProgressStage {
    Preparing,
    StoppingServices,
    RemovingOldFiles,
    CopyingFiles,
    ConfiguringShortcuts,
    ConfiguringFirewall,
    RegisteringTasks,
    RemovingTasks,
}

impl MsiProgressStage {
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::StoppingServices => "stopping_services",
            Self::RemovingOldFiles => "removing_old_files",
            Self::CopyingFiles => "copying_files",
            Self::ConfiguringShortcuts => "configuring_shortcuts",
            Self::ConfiguringFirewall => "configuring_firewall",
            Self::RegisteringTasks => "registering_tasks",
            Self::RemovingTasks => "removing_tasks",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "preparing" => Some(Self::Preparing),
            "stopping_services" => Some(Self::StoppingServices),
            "removing_old_files" => Some(Self::RemovingOldFiles),
            "copying_files" => Some(Self::CopyingFiles),
            "configuring_shortcuts" => Some(Self::ConfiguringShortcuts),
            "configuring_firewall" => Some(Self::ConfiguringFirewall),
            "registering_tasks" => Some(Self::RegisteringTasks),
            "removing_tasks" => Some(Self::RemovingTasks),
            _ => None,
        }
    }

    /// Fallback fraction used for preview mode or before `INSTALLMESSAGE_PROGRESS`
    /// sends its initial reset tick.
    pub const fn fraction(self, is_uninstall: bool) -> f32 {
        if is_uninstall {
            match self {
                Self::Preparing => 0.15,
                Self::StoppingServices => 0.35,
                Self::RemovingTasks => 0.55,
                Self::RemovingOldFiles => 0.78,
                _ => 0.85,
            }
        } else {
            match self {
                Self::Preparing => 0.12,
                Self::StoppingServices => 0.26,
                Self::RemovingOldFiles => 0.40,
                Self::CopyingFiles => 0.56,
                Self::ConfiguringShortcuts => 0.70,
                Self::ConfiguringFirewall => 0.78,
                Self::RegisteringTasks => 0.86,
                Self::RemovingTasks => 0.45,
            }
        }
    }
}

/// Maps an `INSTALLMESSAGE_ACTIONSTART` payload (e.g.
/// `"Action 04:00:01: InstallFiles. Copying new files"`) to a localized stage.
pub fn parse_action_start_stage(message: &str) -> Option<MsiProgressStage> {
    // Format: `Action HH:MM:SS: ActionName. Optional description`
    let after_colon = message.rsplit_once(": ").map_or(message, |(_, r)| r);
    let action = after_colon
        .split(['.', ' '])
        .next()
        .unwrap_or("")
        .trim();
    match action {
        "CostFinalize" | "InstallValidate" | "InstallInitialize" => {
            Some(MsiProgressStage::Preparing)
        }
        "StopTasks" => Some(MsiProgressStage::StoppingServices),
        "UnregisterTasks" => Some(MsiProgressStage::RemovingTasks),
        "RemoveExistingProducts" | "RemoveFiles" => Some(MsiProgressStage::RemovingOldFiles),
        "InstallFiles" => Some(MsiProgressStage::CopyingFiles),
        "CreateShortcuts" | "WriteRegistryValues" => {
            Some(MsiProgressStage::ConfiguringShortcuts)
        }
        a if a.contains("Firewall") => Some(MsiProgressStage::ConfiguringFirewall),
        "RegisterTasks" => Some(MsiProgressStage::RegisteringTasks),
        _ => None,
    }
}

/// Tracks Windows Installer's `INSTALLMESSAGE_PROGRESS` and
/// `INSTALLMESSAGE_ACTIONDATA` callbacks and produces normalized `[0.0, 1.0]`
/// progress fractions.
#[derive(Debug, Default)]
pub struct MsiProgressTracker {
    initialized: bool,
    script_phase: bool,
    backward: bool,
    total: i64,
    current: i64,
    action_data_step: i64,
    high_water: f32,
}

impl MsiProgressTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Processes an `INSTALLMESSAGE_PROGRESS` string (`"1: <op> 2: <v2> 3: <v3> 4: <v4>"`)
    /// and returns an updated overall fraction in `[0.0, 0.92]` (or `[0.0, 0.98]`
    /// for uninstall) when progress has changed.
    pub fn handle_progress_message(&mut self, msg: &str, is_uninstall: bool) -> Option<f32> {
        let (f1, f2, f3, f4) = parse_msi_progress_fields(msg)?;
        match f1 {
            0 => {
                // Reset: f2 = total ticks, f3 = direction (0 fwd / 1 back), f4 = script (1) vs exec (0).
                self.initialized = true;
                self.total = f2.max(1);
                self.backward = f3 == 1;
                self.script_phase = f4 == 1;
                self.current = if self.backward { self.total } else { 0 };
                self.action_data_step = 0;
            }
            1 => {
                // ActionInfo: f2 = ticks per ActionData, f3 = 1 to enable.
                self.action_data_step = if f3 == 1 { f2.max(0) } else { 0 };
                return None;
            }
            2 => {
                if !self.initialized {
                    return None;
                }
                if self.backward {
                    self.current = (self.current - f2).max(0);
                } else {
                    self.current = (self.current + f2).min(self.total);
                }
            }
            3 => {
                if !self.initialized {
                    return None;
                }
                self.total = (self.total + f2).max(1);
            }
            _ => return None,
        }
        Some(self.normalized_fraction(is_uninstall))
    }

    /// Processes an `INSTALLMESSAGE_ACTIONDATA` callback when `ActionInfo`
    /// enabled per-record progress increments.
    pub fn handle_action_data(&mut self, is_uninstall: bool) -> Option<f32> {
        if !self.initialized || self.action_data_step <= 0 {
            return None;
        }
        if self.backward {
            self.current = (self.current - self.action_data_step).max(0);
        } else {
            self.current = (self.current + self.action_data_step).min(self.total);
        }
        Some(self.normalized_fraction(is_uninstall))
    }

    fn normalized_fraction(&mut self, is_uninstall: bool) -> f32 {
        let raw = (self.current as f32 / self.total.max(1) as f32).clamp(0.0, 1.0);
        let max_cap = if is_uninstall { 0.98 } else { 0.92 };
        let mapped = if self.script_phase {
            0.05 + raw * 0.15
        } else {
            0.20 + raw * (max_cap - 0.20)
        };
        if self.backward {
            self.high_water = mapped;
            mapped
        } else {
            if mapped > self.high_water {
                self.high_water = mapped;
            }
            self.high_water
        }
    }
}

fn parse_msi_progress_fields(msg: &str) -> Option<(i64, i64, i64, i64)> {
    let mut f1 = None;
    let mut f2 = 0i64;
    let mut f3 = 0i64;
    let mut f4 = 0i64;
    let mut tokens = msg.split_whitespace();
    while let Some(tok) = tokens.next() {
        let (key, inline_val) = match tok.split_once(':') {
            Some((k, v)) if !v.is_empty() => (k, Some(v)),
            Some((k, _)) => (k, None),
            None => continue,
        };
        let val_str = match inline_val {
            Some(v) => v,
            None => match tokens.next() {
                Some(v) => v,
                None => continue,
            },
        };
        let Ok(val) = val_str.parse::<i64>() else {
            continue;
        };
        match key {
            "1" => f1 = Some(val),
            "2" => f2 = val,
            "3" => f3 = val,
            "4" => f4 = val,
            _ => {}
        }
    }
    f1.map(|v1| (v1, f2, f3, f4))
}

/// Line-oriented IPC events pushed from the elevated MSI worker over the Named Pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    Stage(MsiProgressStage),
    /// Normalized progress in `0..=1000` (permille).
    Progress(u16),
    Error(String),
    Done(u32),
}

impl WorkerEvent {
    pub fn encode(&self) -> String {
        match self {
            Self::Stage(stage) => format!("STAGE {}\n", stage.as_key()),
            Self::Progress(milli) => format!("PROGRESS {}\n", (*milli).min(1000)),
            Self::Error(msg) => {
                let clean = msg.split_whitespace().collect::<Vec<_>>().join(" ");
                format!("ERROR {clean}\n")
            }
            Self::Done(code) => format!("DONE {code}\n"),
        }
    }

    pub fn decode(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        let (tag, rest) = trimmed.split_once(' ')?;
        match tag {
            "STAGE" => MsiProgressStage::from_key(rest.trim()).map(Self::Stage),
            "PROGRESS" => rest.trim().parse::<u16>().ok().map(|v| Self::Progress(v.min(1000))),
            "ERROR" => {
                let msg = rest.trim();
                if msg.is_empty() {
                    None
                } else {
                    Some(Self::Error(msg.to_string()))
                }
            }
            "DONE" => rest.trim().parse::<u32>().ok().map(Self::Done),
            _ => None,
        }
    }
}

/// CLI arguments passed to the elevated `--msi-worker` self-process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerArgs {
    pub pipe_name: String,
    pub action: String, // "install" | "modify" | "repair" | "uninstall"
    pub msi_path: PathBuf,
    pub product_code: Option<String>,
    pub addlocal: Option<String>,
    pub remove: Option<String>,
    pub install_user: Option<String>,
}

impl WorkerArgs {
    pub fn from_operation(
        pipe_name: String,
        msi_path: PathBuf,
        operation: &MsiOperation,
        install_user: Option<String>,
    ) -> Self {
        match operation {
            MsiOperation::InstallOrUpgrade { features } => Self {
                pipe_name,
                action: "install".to_string(),
                msi_path,
                product_code: None,
                addlocal: Some(features.addlocal_csv()),
                remove: None,
                install_user,
            },
            MsiOperation::Modify { features, previous } => Self {
                pipe_name,
                action: "modify".to_string(),
                msi_path,
                product_code: None,
                addlocal: Some(features.addlocal_csv()),
                remove: features.removed_csv(*previous),
                install_user,
            },
            MsiOperation::Repair => Self {
                pipe_name,
                action: "repair".to_string(),
                msi_path,
                product_code: None,
                addlocal: None,
                remove: None,
                install_user,
            },
            MsiOperation::Uninstall { product_code } => Self {
                pipe_name,
                action: "uninstall".to_string(),
                msi_path,
                product_code: product_code.clone(),
                addlocal: None,
                remove: None,
                install_user: None,
            },
        }
    }

    pub fn is_uninstall(&self) -> bool {
        self.action == "uninstall"
    }

    /// Builds the `szCommandLine` properties string passed to `MsiInstallProductW`
    /// or `MsiConfigureProductExW`.
    pub fn msi_properties(&self) -> String {
        let mut parts = vec!["REBOOT=ReallySuppress".to_string()];
        match self.action.as_str() {
            "install" => {
                if let Some(add) = self.addlocal.as_deref().filter(|s| !s.is_empty()) {
                    parts.push(format_msi_property("ADDLOCAL", add));
                }
                if let Some(user) = self.install_user.as_deref().filter(|s| !s.trim().is_empty()) {
                    parts.push(format_msi_property("OMNIPUT_INSTALL_USER", user));
                }
            }
            "modify" => {
                if let Some(add) = self.addlocal.as_deref().filter(|s| !s.is_empty()) {
                    parts.push(format_msi_property("ADDLOCAL", add));
                }
                if let Some(rem) = self.remove.as_deref().filter(|s| !s.is_empty()) {
                    parts.push(format_msi_property("REMOVE", rem));
                }
                if let Some(user) = self.install_user.as_deref().filter(|s| !s.trim().is_empty()) {
                    parts.push(format_msi_property("OMNIPUT_INSTALL_USER", user));
                }
            }
            "repair" => {
                parts.push("REINSTALL=ALL".to_string());
                parts.push("REINSTALLMODE=vomus".to_string());
                if let Some(user) = self.install_user.as_deref().filter(|s| !s.trim().is_empty()) {
                    parts.push(format_msi_property("OMNIPUT_INSTALL_USER", user));
                }
            }
            "uninstall" if self.product_code.as_deref().is_none_or(|s| s.trim().is_empty()) => {
                parts.push("REMOVE=ALL".to_string());
            }
            _ => {}
        }
        parts.join(" ")
    }

    /// Formats the elevated self-process command line for `ShellExecuteExW`.
    pub fn to_cli_parameters(&self) -> String {
        let mut args = vec![
            "--msi-worker".to_string(),
            "--pipe".to_string(),
            self.pipe_name.clone(),
            "--action".to_string(),
            self.action.clone(),
            "--msi".to_string(),
            self.msi_path.to_string_lossy().into_owned(),
        ];
        if let Some(code) = self.product_code.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--product-code".to_string());
            args.push(code.to_string());
        }
        if let Some(add) = self.addlocal.as_deref().filter(|s| !s.is_empty()) {
            args.push("--addlocal".to_string());
            args.push(add.to_string());
        }
        if let Some(rem) = self.remove.as_deref().filter(|s| !s.is_empty()) {
            args.push("--remove".to_string());
            args.push(rem.to_string());
        }
        if let Some(user) = self.install_user.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--user".to_string());
            args.push(user.to_string());
        }
        args.iter()
            .map(|a| quote_windows_arg(a))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Parses `--msi-worker ...` from process arguments. Returns `None` if this
    /// invocation is the normal interactive UI process.
    pub fn parse_from_args(args: impl IntoIterator<Item = String>) -> Option<Self> {
        let mut iter = args.into_iter().skip(1);
        let mut is_worker = false;
        let mut pipe_name = None;
        let mut action = None;
        let mut msi_path = None;
        let mut product_code = None;
        let mut addlocal = None;
        let mut remove = None;
        let mut install_user = None;

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--msi-worker" => is_worker = true,
                "--pipe" => pipe_name = iter.next(),
                "--action" => action = iter.next(),
                "--msi" => msi_path = iter.next().map(PathBuf::from),
                "--product-code" => product_code = iter.next(),
                "--addlocal" => addlocal = iter.next(),
                "--remove" => remove = iter.next(),
                "--user" => install_user = iter.next(),
                _ => {}
            }
        }

        if !is_worker {
            return None;
        }
        Some(Self {
            pipe_name: pipe_name?,
            action: action?,
            msi_path: msi_path?,
            product_code,
            addlocal,
            remove,
            install_user,
        })
    }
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
    fn worker_args_build_msi_properties_and_roundtrip_cli() {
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
        let args = WorkerArgs::from_operation(
            r"\\.\pipe\omniput-installer-123".to_string(),
            PathBuf::from(r"C:\Temp Dir\omniput.msi"),
            &MsiOperation::Modify {
                features: next,
                previous: prev,
            },
            Some(r"MY-PC\John Doe".to_string()),
        );
        let props = args.msi_properties();
        assert!(props.contains("REBOOT=ReallySuppress"));
        assert!(props.contains("ADDLOCAL=Core,Clipboard,Gui,Ref"));
        assert!(props.contains("REMOVE=Overlay"));
        assert!(props.contains(r#"OMNIPUT_INSTALL_USER="MY-PC\John Doe""#));

        let argv = vec![
            "omniput-installer.exe".to_string(),
            "--msi-worker".to_string(),
            "--pipe".to_string(),
            args.pipe_name.clone(),
            "--action".to_string(),
            args.action.clone(),
            "--msi".to_string(),
            args.msi_path.to_string_lossy().into_owned(),
            "--addlocal".to_string(),
            "Core,Clipboard,Gui,Ref".to_string(),
            "--remove".to_string(),
            "Overlay".to_string(),
            "--user".to_string(),
            r"MY-PC\John Doe".to_string(),
        ];
        assert_eq!(WorkerArgs::parse_from_args(argv), Some(args));
    }

    #[test]
    fn progress_tracker_maps_script_and_execute_phases_monotonically() {
        let mut tracker = MsiProgressTracker::new();
        // Script phase reset: total 100, forward, script=1
        let p0 = tracker.handle_progress_message("1: 0 2: 100 3: 0 4: 1", false).unwrap();
        assert!((p0 - 0.05).abs() < 0.01);
        let p1 = tracker.handle_progress_message("1: 2 2: 50", false).unwrap();
        assert!(p1 > p0 && p1 < 0.20);

        // Execute phase reset: total 1000, forward, script=0
        let p2 = tracker.handle_progress_message("1: 0 2: 1000 3: 0 4: 0", false).unwrap();
        assert!(p2 >= 0.20);
        // Enable ActionData stepping of 100 ticks
        assert_eq!(tracker.handle_progress_message("1: 1 2: 100 3: 1", false), None);
        let p3 = tracker.handle_action_data(false).unwrap();
        assert!(p3 > p2);
        // Direct ProgressReport of 500 ticks
        let p4 = tracker.handle_progress_message("1: 2 2: 500", false).unwrap();
        assert!(p4 > p3 && p4 <= 0.92);
    }

    #[test]
    fn action_start_and_worker_event_roundtrip() {
        assert_eq!(
            parse_action_start_stage("Action 04:00:01: InstallFiles. Copying new files"),
            Some(MsiProgressStage::CopyingFiles)
        );
        assert_eq!(
            parse_action_start_stage("Action 04:00:02: Wix4ExecFirewallExceptions."),
            Some(MsiProgressStage::ConfiguringFirewall)
        );

        let ev = WorkerEvent::Error("Error 1722:\r\nRegisterTasks failed".to_string());
        let decoded = WorkerEvent::decode(&ev.encode()).unwrap();
        assert_eq!(
            decoded,
            WorkerEvent::Error("Error 1722: RegisterTasks failed".to_string())
        );
        assert_eq!(
            WorkerEvent::decode(&WorkerEvent::Progress(650).encode()),
            Some(WorkerEvent::Progress(650))
        );
        assert_eq!(
            WorkerEvent::decode(&WorkerEvent::Done(0).encode()),
            Some(WorkerEvent::Done(0))
        );
    }
}
