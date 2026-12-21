#![allow(dead_code)]

//! Cross-platform daemon service installation and lifecycle management
//! (`omniput service install|uninstall|start|stop|restart|status`).
//!
//! All paths, environment lookups, command execution, process waiting, and IPC
//! probes are injectable so tests verify unit files, Task Scheduler XML, and
//! command sequences without touching the real system, home directory, systemd,
//! or Task Scheduler.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use clap::{Args, Subcommand};
use omniput_ipc::{IpcClient, IpcEndpoint};

pub(crate) const WINDOWS_TASK_NAME: &str = "Omniput";
pub(crate) const WINDOWS_CLIPBOARD_TASK_NAME: &str = "Omniput Clipboard";
pub(crate) const WINDOWS_GUI_TASK_NAME: &str = "Omniput GUI";
pub(crate) const WINDOWS_OVERLAY_TASK_NAME: &str = "Omniput Overlay";
pub(crate) const WINDOWS_REF_TASK_NAME: &str = "Omniput Ref";
pub(crate) const WINDOWS_DROP_TASK_NAME: &str = "Omniput Drop";
pub(crate) const WINDOWS_TABLET_TASK_NAME: &str = "Omniput Tablet";
pub(crate) const SYSTEMD_UNIT_NAME: &str = "omniput.service";
pub(crate) const CLIPBOARD_SYSTEMD_UNIT_NAME: &str = "omniput-clipboard.service";
pub(crate) const GUI_SYSTEMD_UNIT_NAME: &str = "omniput-gui.service";
pub(crate) const OVERLAY_SYSTEMD_UNIT_NAME: &str = "omniput-overlay.service";
pub(crate) const REF_SYSTEMD_UNIT_NAME: &str = "omniput-ref.service";
pub(crate) const DROP_SYSTEMD_UNIT_NAME: &str = "omniput-drop.service";
pub(crate) const TABLET_SYSTEMD_UNIT_NAME: &str = "omniput-tablet.service";
pub(crate) const CLI_BINARY_BASE: &str = "omniput";
pub(crate) const DAEMON_BINARY_BASE: &str = "omniput-daemon";
pub(crate) const CLIPBOARD_BINARY_BASE: &str = "omniput-clipboard";
pub(crate) const GUI_BINARY_BASE: &str = "omniput-gui";
pub(crate) const OVERLAY_BINARY_BASE: &str = "omniput-overlay";
pub(crate) const REF_BINARY_BASE: &str = "omniput-ref";
pub(crate) const DROP_BINARY_BASE: &str = "omniput-drop";
pub(crate) const TABLET_BINARY_BASE: &str = "omniput-tablet";

const GRACEFUL_EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const PROCESS_EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

// Parsed once per CLI invocation, so the size of the install variant costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub(crate) enum ServiceCommand {
    /// Enable autostart at login (Windows: register the Task Scheduler tasks
    /// for the binaries the installer placed; Linux: write systemd user units).
    Install(ServiceInstallArgs),
    /// Disable autostart (Windows: remove the tasks; Linux: remove the units).
    Uninstall,
    /// Start the installed omniput-daemon service.
    Start,
    /// Stop the running omniput-daemon service.
    Stop,
    /// Restart the installed omniput-daemon service.
    Restart,
    /// Query service state and verify whether omniput-daemon answers on IPC.
    Status,
}

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct ServiceInstallArgs {
    /// Override this PC's advertised name (recorded in the service definition).
    #[arg(long, value_name = "NAME")]
    pub(crate) name: Option<String>,
    /// Read-only base user config layer (repeatable, recorded in the service definition).
    #[arg(long = "base-config", value_name = "PATH")]
    pub(crate) base_config: Vec<PathBuf>,
    /// Path to user-authored config.ctmt (recorded in the service definition).
    #[arg(long, value_name = "PATH")]
    pub(crate) config: Option<PathBuf>,
    /// Path to core-managed state.ctmt (recorded in the service definition).
    #[arg(long, value_name = "PATH")]
    pub(crate) state: Option<PathBuf>,
    /// Path to trust.ctmt (recorded in the service definition).
    #[arg(long, value_name = "PATH")]
    pub(crate) trust_store: Option<PathBuf>,
    /// Override UDP listen address (`ip:port`, recorded in the service definition).
    #[arg(long, value_name = "ADDR")]
    pub(crate) listen: Option<SocketAddr>,
    /// Test-only safety option: release any exclusive grab automatically after N seconds.
    #[arg(long, value_name = "SECONDS")]
    pub(crate) max_grab: Option<u64>,
    /// Disable mDNS/DNS-SD LAN advertisement and browsing.
    #[arg(long)]
    pub(crate) no_mdns: bool,
    /// Do not install or enable the omniput-clipboard service.
    #[arg(long)]
    pub(crate) no_clipboard: bool,
    /// Also install and autostart `omniput-gui` (minimized to tray).
    #[arg(long)]
    pub(crate) gui: bool,
    /// Also install and autostart `omniput-overlay` (radial menu overlay).
    #[arg(long)]
    pub(crate) overlay: bool,
    /// Also install and autostart `omniput-ref` (floating reference image pinboard).
    #[arg(long = "ref")]
    pub(crate) ref_board: bool,
    /// Also install and autostart `omniput-drop` (overlay-based peer file drop).
    #[arg(long = "drop")]
    pub(crate) drop_mod: bool,
    /// Also install and autostart `omniput-tablet` (Linux tablet button/ring remapper).
    #[arg(long)]
    pub(crate) tablet: bool,
    /// Windows account (`DOMAIN\\name` or a SID) whose logon starts the tasks.
    /// Defaults to the account running this command. The installer passes the
    /// installing user, because its elevated steps run as SYSTEM.
    #[arg(long, value_name = "ACCOUNT")]
    pub(crate) user: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DaemonInstallOptions {
    pub(crate) ipc: Option<PathBuf>,
    pub(crate) base_configs: Vec<PathBuf>,
    pub(crate) config: Option<PathBuf>,
    pub(crate) state: Option<PathBuf>,
    pub(crate) trust_store: Option<PathBuf>,
    pub(crate) name: Option<String>,
    pub(crate) listen: Option<SocketAddr>,
    pub(crate) max_grab: Option<u64>,
    pub(crate) no_mdns: bool,
    pub(crate) no_clipboard: bool,
    pub(crate) gui: bool,
    pub(crate) overlay: bool,
    pub(crate) ref_board: bool,
    pub(crate) drop_mod: bool,
    pub(crate) tablet: bool,
    pub(crate) user: Option<String>,
}

impl DaemonInstallOptions {
    pub(crate) fn from_parts(ipc: Option<PathBuf>, args: &ServiceInstallArgs) -> Self {
        Self {
            ipc,
            base_configs: args.base_config.clone(),
            config: args.config.clone(),
            state: args.state.clone(),
            trust_store: args.trust_store.clone(),
            name: args.name.clone(),
            listen: args.listen,
            max_grab: args.max_grab,
            no_mdns: args.no_mdns,
            no_clipboard: args.no_clipboard,
            gui: args.gui,
            overlay: args.overlay,
            ref_board: args.ref_board,
            drop_mod: args.drop_mod,
            tablet: args.tablet,
            user: args.user.clone(),
        }
    }

    pub(crate) fn validate_and_absolutize(&mut self, cwd: Option<&Path>) -> Result<(), String> {
        if self.max_grab == Some(0) {
            return Err("--max-grab must be at least 1 second".to_string());
        }
        if let Some(name) = &self.name
            && name.trim().is_empty()
        {
            return Err("--name cannot be empty".to_string());
        }
        if let Some(user) = &self.user
            && user.trim().is_empty()
        {
            return Err("--user cannot be empty".to_string());
        }
        if let Some(p) = self.ipc.take() {
            self.ipc = Some(absolutize_cli_path(&p, cwd, true));
        }
        self.base_configs = self
            .base_configs
            .iter()
            .map(|p| absolutize_cli_path(p, cwd, false))
            .collect();
        if let Some(p) = self.config.take() {
            self.config = Some(absolutize_cli_path(&p, cwd, false));
        }
        if let Some(p) = self.state.take() {
            self.state = Some(absolutize_cli_path(&p, cwd, false));
        }
        if let Some(p) = self.trust_store.take() {
            self.trust_store = Some(absolutize_cli_path(&p, cwd, false));
        }
        Ok(())
    }

    pub(crate) fn to_daemon_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(ipc) = &self.ipc {
            args.push("--ipc".to_string());
            args.push(ipc.to_string_lossy().into_owned());
        }
        for base in &self.base_configs {
            args.push("--base-config".to_string());
            args.push(base.to_string_lossy().into_owned());
        }
        if let Some(config) = &self.config {
            args.push("--config".to_string());
            args.push(config.to_string_lossy().into_owned());
        }
        if let Some(state) = &self.state {
            args.push("--state".to_string());
            args.push(state.to_string_lossy().into_owned());
        }
        if let Some(trust) = &self.trust_store {
            args.push("--trust-store".to_string());
            args.push(trust.to_string_lossy().into_owned());
        }
        if let Some(name) = &self.name {
            args.push("--name".to_string());
            args.push(name.clone());
        }
        if let Some(listen) = &self.listen {
            args.push("--listen".to_string());
            args.push(listen.to_string());
        }
        if let Some(max_grab) = self.max_grab {
            args.push("--max-grab".to_string());
            args.push(max_grab.to_string());
        }
        if self.no_mdns {
            args.push("--no-mdns".to_string());
        }
        args
    }

    pub(crate) fn to_clipboard_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(ipc) = &self.ipc {
            args.push("--ipc".to_string());
            args.push(ipc.to_string_lossy().into_owned());
        }
        args
    }
}

pub(crate) fn absolutize_cli_path(
    path: &Path,
    cwd: Option<&Path>,
    allow_win_pipe: bool,
) -> PathBuf {
    let raw = path.to_string_lossy();
    if allow_win_pipe && raw.starts_with(r"\\.\pipe\") {
        return path.to_path_buf();
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match cwd {
        Some(base) => base.join(path),
        None => std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf()),
    }
}

/// Environment lookup abstraction so tests never read or mutate the host env.
pub(crate) trait EnvLookup {
    fn get_var_os(&self, key: &str) -> Option<OsString>;
}

pub(crate) struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get_var_os(&self, key: &str) -> Option<OsString> {
        std::env::var_os(key)
    }
}

/// Output captured from invoking a system management tool (`schtasks` / `systemctl`).
#[derive(Debug, Clone)]
pub(crate) struct CommandOutput {
    pub(crate) status_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl CommandOutput {
    pub(crate) fn success(&self) -> bool {
        self.status_code == Some(0)
    }

    pub(crate) fn combined_detail(&self) -> String {
        let err = self.stderr.trim();
        let out = self.stdout.trim();
        match (out.is_empty(), err.is_empty()) {
            (false, false) => format!("{out}\n{err}"),
            (true, false) => err.to_string(),
            (false, true) => out.to_string(),
            (true, true) => match self.status_code {
                Some(c) => format!("exit code {c}"),
                None => "terminated by signal".to_string(),
            },
        }
    }
}

/// External command execution abstraction for testability.
pub(crate) trait CommandRunner {
    fn run(&self, program: &str, args: &[String]) -> io::Result<CommandOutput>;
}

pub(crate) struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> io::Result<CommandOutput> {
        let out = Command::new(program).args(args).output()?;
        Ok(CommandOutput {
            status_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Summary of a locally registered external module returned by core status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisteredModuleSummary {
    pub(crate) name: String,
    pub(crate) protocol_version: u32,
    pub(crate) config_error_count: usize,
}

/// Summary returned by [`IpcProbe::check_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IpcStatusReport {
    pub(crate) summary: String,
    pub(crate) network_capable: bool,
    pub(crate) local_modules: Vec<RegisteredModuleSummary>,
}

impl IpcStatusReport {
    pub(crate) fn find_module(&self, name: &str) -> Option<&RegisteredModuleSummary> {
        self.local_modules.iter().find(|m| m.name == name)
    }
}

/// IPC probe abstraction so `service status` and `update` are testable without
/// starting a real daemon.
pub(crate) trait IpcProbe {
    fn check_status(&self, endpoint: &IpcEndpoint) -> Result<IpcStatusReport, String>;
}

pub(crate) struct RealIpcProbe;

impl IpcProbe for RealIpcProbe {
    fn check_status(&self, endpoint: &IpcEndpoint) -> Result<IpcStatusReport, String> {
        let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
        let st = client.status().map_err(|e| e.to_string())?;
        let summary = if st.network_capable {
            format!(
                "answering (device={}, fp={}, listen={})",
                st.local_name, st.local_fingerprint, st.listen_addr
            )
        } else {
            format!("answering (device={}, mode=local-only)", st.local_name)
        };
        Ok(IpcStatusReport {
            summary,
            network_capable: st.network_capable,
            local_modules: st
                .local_modules
                .into_iter()
                .map(|m| RegisteredModuleSummary {
                    name: m.name,
                    protocol_version: m.protocol_version,
                    config_error_count: m.config_errors.len(),
                })
                .collect(),
        })
    }
}

pub(crate) fn write_ipc_and_clipboard_status(
    probe: &dyn IpcProbe,
    endpoint: &IpcEndpoint,
    out: &mut dyn Write,
) {
    match probe.check_status(endpoint) {
        Ok(report) => {
            let _ = writeln!(out, "IPC ({endpoint}): {}", report.summary);
            match report.find_module("clipboard") {
                Some(m) if m.config_error_count > 0 => {
                    let _ = writeln!(
                        out,
                        "Clipboard module: registered (v{}, {} config error(s))",
                        m.protocol_version, m.config_error_count
                    );
                }
                Some(m) => {
                    let _ = writeln!(
                        out,
                        "Clipboard module: registered (v{})",
                        m.protocol_version
                    );
                }
                None if report.network_capable => {
                    let _ = writeln!(out, "Clipboard module: not registered with core");
                }
                None => {}
            }
        }
        Err(err) => {
            let _ = writeln!(out, "IPC ({endpoint}): not answering ({err})");
        }
    }
}

/// Process exit waiter abstraction for Windows `stop`/`restart`/`update`.
pub(crate) trait ProcessWaiter {
    fn wait_for_exit(&self, exe_path: &Path, timeout: Duration) -> io::Result<bool>;

    /// Terminates any remaining process whose image path matches `exe_path`
    /// (for example a binary launched outside Task Scheduler).
    fn terminate_matching(&self, _exe_path: &Path) -> io::Result<usize> {
        Ok(0)
    }
}

pub(crate) struct PlatformProcessWaiter;

impl ProcessWaiter for PlatformProcessWaiter {
    fn wait_for_exit(&self, exe_path: &Path, timeout: Duration) -> io::Result<bool> {
        #[cfg(target_os = "windows")]
        {
            crate::sys::wait_for_process_exit_by_path(exe_path, timeout)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (exe_path, timeout);
            Ok(true)
        }
    }

    fn terminate_matching(&self, exe_path: &Path) -> io::Result<usize> {
        #[cfg(target_os = "windows")]
        {
            crate::sys::terminate_processes_by_path(exe_path)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = exe_path;
            Ok(0)
        }
    }
}

/// The admin-only directory the installer places the Windows binaries in.
///
/// Elevated autostart binaries must live where only administrators can write,
/// or replacing one would hand out administrator rights; so this is the only
/// install location.
pub(crate) fn windows_install_dir(env: &dyn EnvLookup) -> PathBuf {
    env.get_var_os("ProgramFiles")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("omniput")
}

pub(crate) fn linux_systemd_unit_path_for(
    unit_name: &str,
    env: &dyn EnvLookup,
) -> Result<PathBuf, String> {
    if let Some(xdg) = env.get_var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Ok(p.join("systemd").join("user").join(unit_name));
        }
    }
    let home = env
        .get_var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            "neither XDG_CONFIG_HOME nor HOME is set; cannot determine systemd user unit directory"
                .to_string()
        })?;
    Ok(home
        .join(".config")
        .join("systemd")
        .join("user")
        .join(unit_name))
}

pub(crate) fn linux_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn linux_clipboard_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(CLIPBOARD_SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn linux_gui_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(GUI_SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn linux_overlay_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(OVERLAY_SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn linux_ref_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(REF_SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn linux_drop_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(DROP_SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn linux_tablet_systemd_unit_path(env: &dyn EnvLookup) -> Result<PathBuf, String> {
    linux_systemd_unit_path_for(TABLET_SYSTEMD_UNIT_NAME, env)
}

pub(crate) fn sibling_binary_path(
    current_exe: &Path,
    binary_name: &str,
) -> Result<PathBuf, String> {
    let dir = current_exe.parent().ok_or_else(|| {
        format!(
            "cannot determine directory containing `{}`",
            current_exe.display()
        )
    })?;
    Ok(dir.join(binary_name))
}

/// Privilege level requested by a Windows Task Scheduler principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskRunLevel {
    HighestAvailable,
    LeastPrivilege,
}

impl TaskRunLevel {
    pub(crate) const fn as_xml_str(self) -> &'static str {
        match self {
            Self::HighestAvailable => "HighestAvailable",
            Self::LeastPrivilege => "LeastPrivilege",
        }
    }
}

/// Typed representation of the Windows Task Scheduler XML definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsTaskSpec {
    pub(crate) description: String,
    pub(crate) user_id: String,
    pub(crate) run_level: TaskRunLevel,
    pub(crate) command: PathBuf,
    pub(crate) arguments: Option<String>,
    pub(crate) restart_interval: String,
    pub(crate) restart_count: u32,
}

impl WindowsTaskSpec {
    pub(crate) fn for_daemon(user_id: String, daemon_exe: PathBuf, daemon_args: &[String]) -> Self {
        let arguments = if daemon_args.is_empty() {
            None
        } else {
            Some(format_windows_command_line(daemon_args))
        };
        Self {
            description: "omniput input sharing daemon".to_string(),
            user_id,
            run_level: TaskRunLevel::HighestAvailable,
            command: daemon_exe,
            arguments,
            restart_interval: "PT1M".to_string(),
            restart_count: 3,
        }
    }

    pub(crate) fn for_clipboard(
        user_id: String,
        clipboard_exe: PathBuf,
        clipboard_args: &[String],
    ) -> Self {
        let arguments = if clipboard_args.is_empty() {
            None
        } else {
            Some(format_windows_command_line(clipboard_args))
        };
        Self {
            description: "omniput clipboard sharing module".to_string(),
            user_id,
            run_level: TaskRunLevel::LeastPrivilege,
            command: clipboard_exe,
            arguments,
            restart_interval: "PT1M".to_string(),
            restart_count: 3,
        }
    }

    pub(crate) fn for_gui(user_id: String, gui_exe: PathBuf) -> Self {
        Self {
            description: "omniput tray and status GUI".to_string(),
            user_id,
            run_level: TaskRunLevel::LeastPrivilege,
            command: gui_exe,
            arguments: Some("--minimized".to_string()),
            restart_interval: "PT1M".to_string(),
            restart_count: 3,
        }
    }

    pub(crate) fn for_overlay(
        user_id: String,
        overlay_exe: PathBuf,
        overlay_args: &[String],
    ) -> Self {
        Self::for_graphical_module(
            "omniput radial menu overlay",
            user_id,
            overlay_exe,
            overlay_args,
        )
    }

    pub(crate) fn for_ref(user_id: String, ref_exe: PathBuf, ref_args: &[String]) -> Self {
        Self::for_graphical_module(
            "omniput floating reference image pinboard",
            user_id,
            ref_exe,
            ref_args,
        )
    }

    pub(crate) fn for_drop(user_id: String, drop_exe: PathBuf, drop_args: &[String]) -> Self {
        Self::for_graphical_module(
            "omniput overlay-based peer file drop",
            user_id,
            drop_exe,
            drop_args,
        )
    }

    pub(crate) fn for_tablet(
        user_id: String,
        tablet_exe: PathBuf,
        tablet_args: &[String],
    ) -> Self {
        Self::for_graphical_module(
            "omniput tablet button/ring remapper and overlay bridge",
            user_id,
            tablet_exe,
            tablet_args,
        )
    }

    fn for_graphical_module(
        description: &str,
        user_id: String,
        exe: PathBuf,
        args: &[String],
    ) -> Self {
        let arguments = if args.is_empty() {
            None
        } else {
            Some(format_windows_command_line(args))
        };
        Self {
            description: description.to_string(),
            user_id,
            run_level: TaskRunLevel::LeastPrivilege,
            command: exe,
            arguments,
            restart_interval: "PT1M".to_string(),
            restart_count: 3,
        }
    }
}

pub(crate) fn escape_xml(input: &str) -> Result<String, String> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch < ' ' && !matches!(ch, '\t' | '\n' | '\r') {
            return Err(format!(
                "value contains invalid XML control character U+{:04X}",
                ch as u32
            ));
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

/// Quotes a single argument according to Windows `CommandLineToArgvW` rules.
pub(crate) fn quote_windows_arg(arg: &str) -> String {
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

pub(crate) fn format_windows_command_line(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Renders a Windows Task Scheduler 1.2 XML definition from typed data.
///
/// The text declares UTF-16 because `schtasks /Create /XML` only accepts
/// UTF-16 files; write it with [`encode_task_xml_file`].
pub(crate) fn render_windows_task_xml(spec: &WindowsTaskSpec) -> Result<String, String> {
    if spec.user_id.trim().is_empty() {
        return Err("task UserId cannot be empty".to_string());
    }
    let desc = escape_xml(&spec.description)?;
    let user_id = escape_xml(&spec.user_id)?;
    let run_level = spec.run_level.as_xml_str();
    let cmd = escape_xml(&spec.command.to_string_lossy())?;
    let interval = escape_xml(&spec.restart_interval)?;

    let args_xml = match &spec.arguments {
        Some(args) if !args.is_empty() => {
            format!("\n      <Arguments>{}</Arguments>", escape_xml(args)?)
        }
        _ => String::new(),
    };

    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
  <RegistrationInfo>\n\
    <Description>{desc}</Description>\n\
  </RegistrationInfo>\n\
  <Triggers>\n\
    <LogonTrigger>\n\
      <Enabled>true</Enabled>\n\
      <UserId>{user_id}</UserId>\n\
    </LogonTrigger>\n\
  </Triggers>\n\
  <Principals>\n\
    <Principal id=\"Author\">\n\
      <UserId>{user_id}</UserId>\n\
      <LogonType>InteractiveToken</LogonType>\n\
      <RunLevel>{run_level}</RunLevel>\n\
    </Principal>\n\
  </Principals>\n\
  <Settings>\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
    <AllowHardTerminate>true</AllowHardTerminate>\n\
    <StartWhenAvailable>true</StartWhenAvailable>\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\n\
    <Enabled>true</Enabled>\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n\
    <RestartOnFailure>\n\
      <Interval>{interval}</Interval>\n\
      <Count>{count}</Count>\n\
    </RestartOnFailure>\n\
  </Settings>\n\
  <Actions Context=\"Author\">\n\
    <Exec>\n\
      <Command>{cmd}</Command>{args_xml}\n\
    </Exec>\n\
  </Actions>\n\
</Task>\n",
        count = spec.restart_count
    ))
}

/// Typed representation of a Linux systemd user service unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemdUnitSpec {
    pub(crate) description: String,
    pub(crate) part_of: Vec<String>,
    pub(crate) after: Vec<String>,
    pub(crate) wanted_by: Vec<String>,
    pub(crate) exec_start: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) restart_sec: u32,
    pub(crate) start_limit_interval_sec: u32,
    pub(crate) start_limit_burst: u32,
}

impl SystemdUnitSpec {
    pub(crate) fn for_daemon(daemon_bin: PathBuf, args: Vec<String>) -> Self {
        Self {
            description: "omniput input sharing daemon".to_string(),
            part_of: vec!["graphical-session.target".to_string()],
            after: vec!["graphical-session.target".to_string()],
            wanted_by: vec!["graphical-session.target".to_string()],
            exec_start: daemon_bin,
            args,
            // Recover promptly (2s) on compositor crash/restart, and allow up to
            // 25 attempts within 120s (~50s of startup tolerance) so slow
            // graphical-session environment imports do not trip `start-limit-hit`.
            restart_sec: 2,
            start_limit_interval_sec: 120,
            start_limit_burst: 25,
        }
    }

    pub(crate) fn for_clipboard(clipboard_bin: PathBuf, args: Vec<String>) -> Self {
        Self {
            description: "omniput clipboard sharing module".to_string(),
            part_of: vec![SYSTEMD_UNIT_NAME.to_string()],
            after: vec![SYSTEMD_UNIT_NAME.to_string()],
            wanted_by: vec![SYSTEMD_UNIT_NAME.to_string()],
            exec_start: clipboard_bin,
            args,
            restart_sec: 2,
            start_limit_interval_sec: 120,
            start_limit_burst: 25,
        }
    }

    pub(crate) fn for_gui(gui_bin: PathBuf) -> Self {
        Self {
            description: "omniput tray and status GUI".to_string(),
            part_of: vec!["graphical-session.target".to_string()],
            after: vec![
                "graphical-session.target".to_string(),
                SYSTEMD_UNIT_NAME.to_string(),
            ],
            wanted_by: vec!["graphical-session.target".to_string()],
            exec_start: gui_bin,
            args: vec!["--minimized".to_string()],
            restart_sec: 2,
            start_limit_interval_sec: 120,
            start_limit_burst: 25,
        }
    }

    pub(crate) fn for_overlay(overlay_bin: PathBuf, args: Vec<String>) -> Self {
        Self::for_graphical_module("omniput radial menu overlay", overlay_bin, args)
    }

    pub(crate) fn for_ref(ref_bin: PathBuf, args: Vec<String>) -> Self {
        Self::for_graphical_module("omniput floating reference image pinboard", ref_bin, args)
    }

    pub(crate) fn for_drop(drop_bin: PathBuf, args: Vec<String>) -> Self {
        Self::for_graphical_module("omniput overlay-based peer file drop", drop_bin, args)
    }

    pub(crate) fn for_tablet(tablet_bin: PathBuf, args: Vec<String>) -> Self {
        Self {
            description: "omniput tablet button/ring remapper and overlay bridge".to_string(),
            part_of: vec![SYSTEMD_UNIT_NAME.to_string()],
            after: vec![SYSTEMD_UNIT_NAME.to_string()],
            wanted_by: vec![SYSTEMD_UNIT_NAME.to_string()],
            exec_start: tablet_bin,
            args,
            restart_sec: 2,
            start_limit_interval_sec: 120,
            start_limit_burst: 25,
        }
    }

    fn for_graphical_module(description: &str, bin: PathBuf, args: Vec<String>) -> Self {
        Self {
            description: description.to_string(),
            part_of: vec!["graphical-session.target".to_string()],
            after: vec![
                "graphical-session.target".to_string(),
                SYSTEMD_UNIT_NAME.to_string(),
            ],
            wanted_by: vec!["graphical-session.target".to_string()],
            exec_start: bin,
            args,
            restart_sec: 2,
            start_limit_interval_sec: 120,
            start_limit_burst: 25,
        }
    }
}

fn escape_systemd_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
    let escaped_pct = arg.replace('%', "%%");
    if !needs_quotes {
        return escaped_pct;
    }
    let mut out = String::with_capacity(escaped_pct.len() + 2);
    out.push('"');
    for ch in escaped_pct.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

pub(crate) fn format_systemd_exec_start(bin: &Path, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(escape_systemd_arg(&bin.to_string_lossy()));
    for a in args {
        parts.push(escape_systemd_arg(a));
    }
    parts.join(" ")
}

/// Renders a systemd user unit file from typed data.
pub(crate) fn render_systemd_unit(spec: &SystemdUnitSpec) -> String {
    let exec_start = format_systemd_exec_start(&spec.exec_start, &spec.args);
    let part_of = spec.part_of.join(" ");
    let after = spec.after.join(" ");
    let wanted_by = spec.wanted_by.join(" ");
    format!(
        "[Unit]\n\
Description={desc}\n\
PartOf={part_of}\n\
After={after}\n\
# Allow 25 restarts in 120s (~50s at RestartSec=2) so slow session env imports survive.\n\
StartLimitIntervalSec={limit_interval}\n\
StartLimitBurst={limit_burst}\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec_start}\n\
Restart=on-failure\n\
RestartSec={restart_sec}\n\
\n\
[Install]\n\
WantedBy={wanted_by}\n",
        desc = spec.description,
        limit_interval = spec.start_limit_interval_sec,
        limit_burst = spec.start_limit_burst,
        restart_sec = spec.restart_sec
    )
}

pub(crate) fn resolve_windows_user_id(env: &dyn EnvLookup) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    if let Ok(sam) = crate::sys::current_user_sam_name()
        && !sam.trim().is_empty()
    {
        return Ok(sam);
    }
    let username = env
        .get_var_os("USERNAME")
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned())
        .ok_or_else(|| "cannot determine current Windows user name (USERNAME unset)".to_string())?;
    let domain = env
        .get_var_os("USERDOMAIN")
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned());
    Ok(match domain {
        Some(d) => format!("{d}\\{username}"),
        None => username,
    })
}

fn paths_refer_to_same_windows_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> String {
        let s = p.to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        s.replace('/', "\\").to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn schtasks_run(runner: &dyn CommandRunner, args: &[&str]) -> Result<CommandOutput, String> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    runner
        .run("schtasks.exe", &owned)
        .map_err(|e| format!("failed to run schtasks.exe: {e}"))
}

fn systemctl_user_run(runner: &dyn CommandRunner, args: &[&str]) -> Result<CommandOutput, String> {
    let mut owned = Vec::with_capacity(args.len() + 1);
    owned.push("--user".to_string());
    owned.extend(args.iter().map(|s| (*s).to_string()));
    runner
        .run("systemctl", &owned)
        .map_err(|e| format!("failed to run systemctl --user: {e}"))
}

pub(crate) struct WindowsServiceEnv<'a> {
    pub(crate) env: &'a dyn EnvLookup,
    pub(crate) runner: &'a dyn CommandRunner,
    pub(crate) waiter: &'a dyn ProcessWaiter,
    pub(crate) ipc_probe: &'a dyn IpcProbe,
}

fn register_windows_task(
    runner: &dyn CommandRunner,
    task_name: &str,
    spec: &WindowsTaskSpec,
    temp_dir: &Path,
    xml_tag: &str,
) -> Result<(), String> {
    let xml = render_windows_task_xml(spec)?;
    let xml_path = temp_dir.join(format!("omniput-{xml_tag}-{}.xml", std::process::id()));
    fs::write(&xml_path, encode_task_xml_file(&xml)).map_err(|e| {
        format!(
            "failed to write temporary task XML `{}`: {e}",
            xml_path.display()
        )
    })?;
    let xml_str = xml_path.to_string_lossy().into_owned();
    let create_res = schtasks_run(
        runner,
        &["/Create", "/TN", task_name, "/XML", &xml_str, "/F"],
    );
    let _ = fs::remove_file(&xml_path);
    let create_out = create_res?;
    if !create_out.success() {
        return Err(format!(
            "schtasks /Create ({task_name}) failed: {}",
            create_out.combined_detail()
        ));
    }
    Ok(())
}

fn stop_and_wait_process(
    waiter: &dyn ProcessWaiter,
    exe_path: &Path,
    label: &str,
    phase: &str,
) -> Result<(), String> {
    let exited = waiter
        .wait_for_exit(exe_path, GRACEFUL_EXIT_WAIT_TIMEOUT)
        .map_err(|e| format!("failed waiting for {label} to exit: {e}"))?;
    if exited {
        return Ok(());
    }
    // Any remaining instance was likely started outside Task Scheduler (e.g.
    // Start Menu, installer Finish checkbox, or tray auto-launch); terminate it
    // so MSI does not rename the locked binary into `C:\Config.Msi\*.rbf`.
    let _ = waiter.terminate_matching(exe_path);
    let exited_after_term = waiter
        .wait_for_exit(exe_path, PROCESS_EXIT_WAIT_TIMEOUT)
        .map_err(|e| format!("failed waiting for {label} to exit: {e}"))?;
    if !exited_after_term {
        return Err(format!(
            "timed out waiting for `{}` to exit before {phase}",
            exe_path.display()
        ));
    }
    Ok(())
}

fn wait_if_exe_exists(
    waiter: &dyn ProcessWaiter,
    exe_path: &Path,
    label: &str,
    phase: &str,
) -> Result<(), String> {
    if exe_path.exists() {
        stop_and_wait_process(waiter, exe_path, label, phase)?;
    }
    Ok(())
}

fn delete_windows_task_if_present(
    runner: &dyn CommandRunner,
    task_name: &str,
) -> Result<bool, String> {
    let query_out = schtasks_run(runner, &["/Query", "/TN", task_name])?;
    if !query_out.success() {
        return Ok(false);
    }
    let del_out = schtasks_run(runner, &["/Delete", "/TN", task_name, "/F"])?;
    if !del_out.success() {
        return Err(format!(
            "schtasks /Delete ({task_name}) failed: {}",
            del_out.combined_detail()
        ));
    }
    Ok(true)
}

fn is_windows_task_registered(runner: &dyn CommandRunner, task_name: &str) -> Result<bool, String> {
    let q = schtasks_run(runner, &["/Query", "/TN", task_name])?;
    Ok(q.success())
}

fn print_windows_task_status(
    runner: &dyn CommandRunner,
    task_name: &str,
    out: &mut dyn Write,
) -> Result<(), String> {
    let q = schtasks_run(runner, &["/Query", "/TN", task_name, "/FO", "LIST"])?;
    if q.success() {
        let _ = writeln!(out, "Task `{task_name}`:");
        for line in q.stdout.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let _ = writeln!(out, "  {trimmed}");
            }
        }
    } else {
        let _ = writeln!(
            out,
            "Task `{task_name}`: not registered ({})",
            q.combined_detail()
        );
    }
    Ok(())
}

/// A Task Scheduler task besides the daemon's, each started by its own
/// install flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionalTask {
    Clipboard,
    Gui,
    Overlay,
    Ref,
    Drop,
    Tablet,
}

impl OptionalTask {
    /// Start order; tasks stop in the reverse order, before the daemon.
    const ALL: [Self; 6] = [
        Self::Clipboard,
        Self::Gui,
        Self::Overlay,
        Self::Ref,
        Self::Drop,
        Self::Tablet,
    ];

    const fn task_name(self) -> &'static str {
        match self {
            Self::Clipboard => WINDOWS_CLIPBOARD_TASK_NAME,
            Self::Gui => WINDOWS_GUI_TASK_NAME,
            Self::Overlay => WINDOWS_OVERLAY_TASK_NAME,
            Self::Ref => WINDOWS_REF_TASK_NAME,
            Self::Drop => WINDOWS_DROP_TASK_NAME,
            Self::Tablet => WINDOWS_TABLET_TASK_NAME,
        }
    }

    const fn exe_name(self) -> &'static str {
        match self {
            Self::Clipboard => "omniput-clipboard.exe",
            Self::Gui => "omniput-gui.exe",
            Self::Overlay => "omniput-overlay.exe",
            Self::Ref => "omniput-ref.exe",
            Self::Drop => "omniput-drop.exe",
            Self::Tablet => "omniput-tablet.exe",
        }
    }

    const fn xml_tag(self) -> &'static str {
        match self {
            Self::Clipboard => "clipboard-task",
            Self::Gui => "gui-task",
            Self::Overlay => "overlay-task",
            Self::Ref => "ref-task",
            Self::Drop => "drop-task",
            Self::Tablet => "tablet-task",
        }
    }

    const fn selected(self, opts: &DaemonInstallOptions) -> bool {
        match self {
            Self::Clipboard => !opts.no_clipboard,
            Self::Gui => opts.gui,
            Self::Overlay => opts.overlay,
            Self::Ref => opts.ref_board,
            Self::Drop => opts.drop_mod,
            Self::Tablet => opts.tablet,
        }
    }

    fn spec(self, user_id: String, exe: PathBuf, opts: &DaemonInstallOptions) -> WindowsTaskSpec {
        let module_args = opts.to_clipboard_args();
        match self {
            Self::Clipboard => WindowsTaskSpec::for_clipboard(user_id, exe, &module_args),
            Self::Gui => WindowsTaskSpec::for_gui(user_id, exe),
            Self::Overlay => WindowsTaskSpec::for_overlay(user_id, exe, &module_args),
            Self::Ref => WindowsTaskSpec::for_ref(user_id, exe, &module_args),
            Self::Drop => WindowsTaskSpec::for_drop(user_id, exe, &module_args),
            Self::Tablet => WindowsTaskSpec::for_tablet(user_id, exe, &module_args),
        }
    }
}

/// Ends every omniput task, modules first and the daemon last, and waits for
/// each binary to exit so the installer can replace it.
fn stop_windows_tasks(
    ctx: &WindowsServiceEnv<'_>,
    install_dir: &Path,
    phase: &str,
) -> Result<(), String> {
    for task in OptionalTask::ALL.iter().rev() {
        let _ = schtasks_run(ctx.runner, &["/End", "/TN", task.task_name()]);
        wait_if_exe_exists(
            ctx.waiter,
            &install_dir.join(task.exe_name()),
            task.exe_name(),
            phase,
        )?;
    }
    let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_TASK_NAME]);
    wait_if_exe_exists(
        ctx.waiter,
        &install_dir.join("omniput-daemon-lan.exe"),
        "omniput-daemon-lan.exe",
        phase,
    )?;
    wait_if_exe_exists(
        ctx.waiter,
        &install_dir.join("omniput-daemon.exe"),
        "omniput-daemon.exe",
        phase,
    )
}

fn run_windows_task(runner: &dyn CommandRunner, task_name: &str) -> Result<(), String> {
    let out = schtasks_run(runner, &["/Run", "/TN", task_name])?;
    if out.success() {
        Ok(())
    } else {
        Err(format!(
            "schtasks /Run ({task_name}) failed: {}",
            out.combined_detail()
        ))
    }
}

/// Registers and starts the logon tasks for the binaries the installer
/// placed next to this `omniput.exe`, and removes the tasks of modules that
/// are not selected. It never places files: the installer owns them.
pub(crate) fn install_windows_service(
    current_exe: &Path,
    mut opts: DaemonInstallOptions,
    ctx: &WindowsServiceEnv<'_>,
    temp_dir: &Path,
    out: &mut dyn Write,
) -> Result<(), String> {
    opts.validate_and_absolutize(None)?;
    let install_dir = windows_install_dir(ctx.env);
    let running_from = current_exe.parent().ok_or_else(|| {
        format!(
            "cannot determine directory containing `{}`",
            current_exe.display()
        )
    })?;
    if !paths_refer_to_same_windows_file(running_from, &install_dir) {
        return Err(format!(
            "`omniput service install` registers the binaries the omniput installer placed in `{}`, \
             but this `omniput.exe` runs from `{}`; install omniput with its MSI installer",
            install_dir.display(),
            running_from.display()
        ));
    }

    // Prefer the LAN-capable daemon when the optional `LanSharing` feature is
    // installed; otherwise register the local-only `omniput-daemon.exe`.
    let lan_daemon_exe = install_dir.join("omniput-daemon-lan.exe");
    let daemon_exe = if lan_daemon_exe.is_file() {
        lan_daemon_exe
    } else {
        install_dir.join("omniput-daemon.exe")
    };
    let selected: Vec<OptionalTask> = OptionalTask::ALL
        .into_iter()
        .filter(|task| task.selected(&opts))
        .collect();
    for exe in std::iter::once(daemon_exe.clone()).chain(
        selected
            .iter()
            .map(|task| install_dir.join(task.exe_name())),
    ) {
        if !exe.is_file() {
            return Err(format!(
                "`{}` is missing; repair omniput from Apps & Features",
                exe.display()
            ));
        }
    }

    stop_windows_tasks(ctx, &install_dir, "install")?;

    let user_id = match &opts.user {
        Some(user) => {
            #[cfg(target_os = "windows")]
            if user.starts_with("S-1-")
                && let Ok(sam) = crate::sys::resolve_sid_to_sam_name(user)
                && !sam.trim().is_empty()
            {
                sam
            } else {
                user.clone()
            }
            #[cfg(not(target_os = "windows"))]
            {
                user.clone()
            }
        }
        None => resolve_windows_user_id(ctx.env)?,
    };
    let daemon_args = opts.to_daemon_args();
    let daemon_spec = WindowsTaskSpec::for_daemon(user_id.clone(), daemon_exe, &daemon_args);
    register_windows_task(
        ctx.runner,
        WINDOWS_TASK_NAME,
        &daemon_spec,
        temp_dir,
        "task",
    )?;
    for task in OptionalTask::ALL {
        if selected.contains(&task) {
            let spec = task.spec(user_id.clone(), install_dir.join(task.exe_name()), &opts);
            register_windows_task(
                ctx.runner,
                task.task_name(),
                &spec,
                temp_dir,
                task.xml_tag(),
            )?;
        } else if delete_windows_task_if_present(ctx.runner, task.task_name())? {
            let _ = writeln!(out, "Removed Task Scheduler task `{}`.", task.task_name());
        }
    }

    run_windows_task(ctx.runner, WINDOWS_TASK_NAME)?;
    for task in &selected {
        run_windows_task(ctx.runner, task.task_name())?;
    }

    let _ = writeln!(
        out,
        "Registered and started Task Scheduler task `{WINDOWS_TASK_NAME}` (HighestAvailable) for `{user_id}`."
    );
    for task in &selected {
        let _ = writeln!(
            out,
            "Registered and started Task Scheduler task `{}` (LeastPrivilege).",
            task.task_name()
        );
    }
    if !daemon_args.is_empty() {
        let _ = writeln!(
            out,
            "Daemon options: {} (rerun `omniput service install ...` to change).",
            format_windows_command_line(&daemon_args)
        );
    }
    Ok(())
}

/// Stops and removes every omniput logon task. The installer removes the files.
pub(crate) fn uninstall_windows_service(
    ctx: &WindowsServiceEnv<'_>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let install_dir = windows_install_dir(ctx.env);
    stop_windows_tasks(ctx, &install_dir, "uninstall")?;

    let mut removed_any = false;
    let task_names = OptionalTask::ALL
        .iter()
        .rev()
        .map(|task| task.task_name())
        .chain(std::iter::once(WINDOWS_TASK_NAME));
    for task_name in task_names {
        if delete_windows_task_if_present(ctx.runner, task_name)? {
            removed_any = true;
            let _ = writeln!(out, "Removed Task Scheduler task `{task_name}`.");
        }
    }
    if !removed_any {
        let _ = writeln!(out, "omniput service is not installed.");
    }
    Ok(())
}

pub(crate) fn control_windows_service(
    action: &ServiceCommand,
    ctx: &WindowsServiceEnv<'_>,
    endpoint: &IpcEndpoint,
    out: &mut dyn Write,
) -> Result<(), String> {
    let install_dir = windows_install_dir(ctx.env);
    let dst_daemon = install_dir.join("omniput-daemon.exe");
    let dst_daemon_lan = install_dir.join("omniput-daemon-lan.exe");
    let dst_clipboard = install_dir.join("omniput-clipboard.exe");
    let dst_gui = install_dir.join("omniput-gui.exe");
    let dst_overlay = install_dir.join("omniput-overlay.exe");
    let dst_ref = install_dir.join("omniput-ref.exe");
    let dst_drop = install_dir.join("omniput-drop.exe");
    let dst_tablet = install_dir.join("omniput-tablet.exe");

    match action {
        ServiceCommand::Start => {
            let res = schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_TASK_NAME])?;
            if !res.success() {
                return Err(format!("schtasks /Run failed: {}", res.combined_detail()));
            }
            let _ = writeln!(out, "Started Task Scheduler task `{WINDOWS_TASK_NAME}`.");
            if is_windows_task_registered(ctx.runner, WINDOWS_CLIPBOARD_TASK_NAME)? {
                let clip_res =
                    schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_CLIPBOARD_TASK_NAME])?;
                if !clip_res.success() {
                    return Err(format!(
                        "schtasks /Run ({WINDOWS_CLIPBOARD_TASK_NAME}) failed: {}",
                        clip_res.combined_detail()
                    ));
                }
                let _ = writeln!(
                    out,
                    "Started Task Scheduler task `{WINDOWS_CLIPBOARD_TASK_NAME}`."
                );
            }
            if is_windows_task_registered(ctx.runner, WINDOWS_GUI_TASK_NAME)? {
                let gui_res = schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_GUI_TASK_NAME])?;
                if !gui_res.success() {
                    return Err(format!(
                        "schtasks /Run ({WINDOWS_GUI_TASK_NAME}) failed: {}",
                        gui_res.combined_detail()
                    ));
                }
                let _ = writeln!(
                    out,
                    "Started Task Scheduler task `{WINDOWS_GUI_TASK_NAME}`."
                );
            }
            if is_windows_task_registered(ctx.runner, WINDOWS_OVERLAY_TASK_NAME)? {
                let ov_res = schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_OVERLAY_TASK_NAME])?;
                if !ov_res.success() {
                    return Err(format!(
                        "schtasks /Run ({WINDOWS_OVERLAY_TASK_NAME}) failed: {}",
                        ov_res.combined_detail()
                    ));
                }
                let _ = writeln!(
                    out,
                    "Started Task Scheduler task `{WINDOWS_OVERLAY_TASK_NAME}`."
                );
            }
            for task_name in [
                WINDOWS_REF_TASK_NAME,
                WINDOWS_DROP_TASK_NAME,
                WINDOWS_TABLET_TASK_NAME,
            ] {
                if is_windows_task_registered(ctx.runner, task_name)? {
                    let res = schtasks_run(ctx.runner, &["/Run", "/TN", task_name])?;
                    if !res.success() {
                        return Err(format!(
                            "schtasks /Run ({task_name}) failed: {}",
                            res.combined_detail()
                        ));
                    }
                    let _ = writeln!(out, "Started Task Scheduler task `{task_name}`.");
                }
            }
            Ok(())
        }
        ServiceCommand::Stop => {
            for (task_name, exe_path, exe_name) in [
                (WINDOWS_TABLET_TASK_NAME, &dst_tablet, "omniput-tablet.exe"),
                (WINDOWS_DROP_TASK_NAME, &dst_drop, "omniput-drop.exe"),
                (WINDOWS_REF_TASK_NAME, &dst_ref, "omniput-ref.exe"),
                (WINDOWS_OVERLAY_TASK_NAME, &dst_overlay, "omniput-overlay.exe"),
                (WINDOWS_GUI_TASK_NAME, &dst_gui, "omniput-gui.exe"),
                (
                    WINDOWS_CLIPBOARD_TASK_NAME,
                    &dst_clipboard,
                    "omniput-clipboard.exe",
                ),
            ] {
                if is_windows_task_registered(ctx.runner, task_name)? {
                    let res = schtasks_run(ctx.runner, &["/End", "/TN", task_name])?;
                    if !res.success() {
                        return Err(format!(
                            "schtasks /End ({task_name}) failed: {}",
                            res.combined_detail()
                        ));
                    }
                    wait_if_exe_exists(ctx.waiter, exe_path, exe_name, "stop")?;
                    let _ = writeln!(out, "Stopped Task Scheduler task `{task_name}`.");
                } else {
                    // Stop any instance launched outside Task Scheduler (e.g.
                    // Start Menu or tray auto-launch) so MSI can replace it cleanly.
                    wait_if_exe_exists(ctx.waiter, exe_path, exe_name, "stop")?;
                }
            }
            let res = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_TASK_NAME])?;
            if !res.success() {
                return Err(format!("schtasks /End failed: {}", res.combined_detail()));
            }
            wait_if_exe_exists(ctx.waiter, &dst_daemon_lan, "omniput-daemon-lan.exe", "stop")?;
            stop_and_wait_process(ctx.waiter, &dst_daemon, "omniput-daemon.exe", "stop")?;
            let _ = writeln!(out, "Stopped Task Scheduler task `{WINDOWS_TASK_NAME}`.");
            Ok(())
        }
        ServiceCommand::Restart => {
            let has_tablet = is_windows_task_registered(ctx.runner, WINDOWS_TABLET_TASK_NAME)?;
            if has_tablet {
                let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_TABLET_TASK_NAME]);
            }
            wait_if_exe_exists(ctx.waiter, &dst_tablet, "omniput-tablet.exe", "restart")?;
            let has_drop = is_windows_task_registered(ctx.runner, WINDOWS_DROP_TASK_NAME)?;
            if has_drop {
                let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_DROP_TASK_NAME]);
            }
            wait_if_exe_exists(ctx.waiter, &dst_drop, "omniput-drop.exe", "restart")?;
            let has_ref = is_windows_task_registered(ctx.runner, WINDOWS_REF_TASK_NAME)?;
            if has_ref {
                let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_REF_TASK_NAME]);
            }
            wait_if_exe_exists(ctx.waiter, &dst_ref, "omniput-ref.exe", "restart")?;
            let has_overlay = is_windows_task_registered(ctx.runner, WINDOWS_OVERLAY_TASK_NAME)?;
            if has_overlay {
                let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_OVERLAY_TASK_NAME]);
            }
            wait_if_exe_exists(ctx.waiter, &dst_overlay, "omniput-overlay.exe", "restart")?;
            let has_gui = is_windows_task_registered(ctx.runner, WINDOWS_GUI_TASK_NAME)?;
            if has_gui {
                let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_GUI_TASK_NAME]);
            }
            wait_if_exe_exists(ctx.waiter, &dst_gui, "omniput-gui.exe", "restart")?;
            let has_clipboard =
                is_windows_task_registered(ctx.runner, WINDOWS_CLIPBOARD_TASK_NAME)?;
            if has_clipboard {
                let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_CLIPBOARD_TASK_NAME]);
            }
            wait_if_exe_exists(
                ctx.waiter,
                &dst_clipboard,
                "omniput-clipboard.exe",
                "restart",
            )?;
            let _ = schtasks_run(ctx.runner, &["/End", "/TN", WINDOWS_TASK_NAME]);
            wait_if_exe_exists(
                ctx.waiter,
                &dst_daemon_lan,
                "omniput-daemon-lan.exe",
                "restart",
            )?;
            stop_and_wait_process(ctx.waiter, &dst_daemon, "omniput-daemon.exe", "restart")?;
            let res = schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_TASK_NAME])?;
            if !res.success() {
                return Err(format!("schtasks /Run failed: {}", res.combined_detail()));
            }
            let _ = writeln!(out, "Restarted Task Scheduler task `{WINDOWS_TASK_NAME}`.");
            if has_clipboard {
                let clip_res =
                    schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_CLIPBOARD_TASK_NAME])?;
                if !clip_res.success() {
                    return Err(format!(
                        "schtasks /Run ({WINDOWS_CLIPBOARD_TASK_NAME}) failed: {}",
                        clip_res.combined_detail()
                    ));
                }
                let _ = writeln!(
                    out,
                    "Restarted Task Scheduler task `{WINDOWS_CLIPBOARD_TASK_NAME}`."
                );
            }
            if has_gui {
                let gui_res = schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_GUI_TASK_NAME])?;
                if !gui_res.success() {
                    return Err(format!(
                        "schtasks /Run ({WINDOWS_GUI_TASK_NAME}) failed: {}",
                        gui_res.combined_detail()
                    ));
                }
                let _ = writeln!(
                    out,
                    "Restarted Task Scheduler task `{WINDOWS_GUI_TASK_NAME}`."
                );
            }
            if has_overlay {
                let ov_res = schtasks_run(ctx.runner, &["/Run", "/TN", WINDOWS_OVERLAY_TASK_NAME])?;
                if !ov_res.success() {
                    return Err(format!(
                        "schtasks /Run ({WINDOWS_OVERLAY_TASK_NAME}) failed: {}",
                        ov_res.combined_detail()
                    ));
                }
                let _ = writeln!(
                    out,
                    "Restarted Task Scheduler task `{WINDOWS_OVERLAY_TASK_NAME}`."
                );
            }
            for (enabled, task_name) in [
                (has_ref, WINDOWS_REF_TASK_NAME),
                (has_drop, WINDOWS_DROP_TASK_NAME),
                (has_tablet, WINDOWS_TABLET_TASK_NAME),
            ] {
                if enabled {
                    let res = schtasks_run(ctx.runner, &["/Run", "/TN", task_name])?;
                    if !res.success() {
                        return Err(format!(
                            "schtasks /Run ({task_name}) failed: {}",
                            res.combined_detail()
                        ));
                    }
                    let _ = writeln!(out, "Restarted Task Scheduler task `{task_name}`.");
                }
            }
            Ok(())
        }
        ServiceCommand::Status => {
            print_windows_task_status(ctx.runner, WINDOWS_TASK_NAME, out)?;
            print_windows_task_status(ctx.runner, WINDOWS_CLIPBOARD_TASK_NAME, out)?;
            for task_name in [
                WINDOWS_GUI_TASK_NAME,
                WINDOWS_OVERLAY_TASK_NAME,
                WINDOWS_REF_TASK_NAME,
                WINDOWS_DROP_TASK_NAME,
                WINDOWS_TABLET_TASK_NAME,
            ] {
                if is_windows_task_registered(ctx.runner, task_name)? {
                    print_windows_task_status(ctx.runner, task_name, out)?;
                }
            }
            write_ipc_and_clipboard_status(ctx.ipc_probe, endpoint, out);
            Ok(())
        }
        ServiceCommand::Install(_) | ServiceCommand::Uninstall => {
            unreachable!("handled by install/uninstall path")
        }
    }
}

pub(crate) fn install_linux_service(
    current_exe: &Path,
    mut opts: DaemonInstallOptions,
    env: &dyn EnvLookup,
    runner: &dyn CommandRunner,
    out: &mut dyn Write,
) -> Result<(), String> {
    opts.validate_and_absolutize(None)?;
    if opts.user.is_some() {
        return Err("--user only applies on Windows".to_string());
    }
    let unit_path = linux_systemd_unit_path(env)?;
    let clipboard_unit_path = linux_clipboard_systemd_unit_path(env)?;
    let daemon_path = sibling_binary_path(current_exe, DAEMON_BINARY_BASE)?;
    if !daemon_path.is_file() {
        return Err(format!(
            "cannot find `{}` next to running `{}`; keep omniput and omniput-daemon together when installing",
            daemon_path.display(),
            current_exe.display()
        ));
    }
    let daemon_abs = fs::canonicalize(&daemon_path)
        .unwrap_or_else(|_| absolutize_cli_path(&daemon_path, None, false));

    let clipboard_abs = if opts.no_clipboard {
        None
    } else {
        let clipboard_path = sibling_binary_path(current_exe, CLIPBOARD_BINARY_BASE)?;
        if !clipboard_path.is_file() {
            return Err(format!(
                "cannot find `{}` next to running `{}`; keep omniput and omniput-clipboard together when installing (or pass --no-clipboard)",
                clipboard_path.display(),
                current_exe.display()
            ));
        }
        Some(
            fs::canonicalize(&clipboard_path)
                .unwrap_or_else(|_| absolutize_cli_path(&clipboard_path, None, false)),
        )
    };
    let gui_abs = if opts.gui {
        let gui_path = sibling_binary_path(current_exe, GUI_BINARY_BASE)?;
        if !gui_path.is_file() {
            return Err(format!(
                "cannot find `{}` next to running `{}`; keep omniput-gui next to omniput when installing with --gui",
                gui_path.display(),
                current_exe.display()
            ));
        }
        Some(
            fs::canonicalize(&gui_path)
                .unwrap_or_else(|_| absolutize_cli_path(&gui_path, None, false)),
        )
    } else {
        None
    };

    let overlay_abs = if opts.overlay {
        let overlay_path = sibling_binary_path(current_exe, OVERLAY_BINARY_BASE)?;
        if !overlay_path.is_file() {
            return Err(format!(
                "cannot find `{}` next to running `{}`; keep omniput-overlay next to omniput when installing with --overlay",
                overlay_path.display(),
                current_exe.display()
            ));
        }
        Some(
            fs::canonicalize(&overlay_path)
                .unwrap_or_else(|_| absolutize_cli_path(&overlay_path, None, false)),
        )
    } else {
        None
    };

    let ref_abs = if opts.ref_board {
        let ref_path = sibling_binary_path(current_exe, REF_BINARY_BASE)?;
        if !ref_path.is_file() {
            return Err(format!(
                "cannot find `{}` next to running `{}`; keep omniput-ref next to omniput when installing with --ref",
                ref_path.display(),
                current_exe.display()
            ));
        }
        Some(
            fs::canonicalize(&ref_path)
                .unwrap_or_else(|_| absolutize_cli_path(&ref_path, None, false)),
        )
    } else {
        None
    };

    let drop_abs = if opts.drop_mod {
        let drop_path = sibling_binary_path(current_exe, DROP_BINARY_BASE)?;
        if !drop_path.is_file() {
            return Err(format!(
                "cannot find `{}` next to running `{}`; keep omniput-drop next to omniput when installing with --drop",
                drop_path.display(),
                current_exe.display()
            ));
        }
        Some(
            fs::canonicalize(&drop_path)
                .unwrap_or_else(|_| absolutize_cli_path(&drop_path, None, false)),
        )
    } else {
        None
    };

    let tablet_abs = if opts.tablet {
        let tablet_path = sibling_binary_path(current_exe, TABLET_BINARY_BASE)?;
        if !tablet_path.is_file() {
            return Err(format!(
                "cannot find `{}` next to running `{}`; keep omniput-tablet next to omniput when installing with --tablet",
                tablet_path.display(),
                current_exe.display()
            ));
        }
        Some(
            fs::canonicalize(&tablet_path)
                .unwrap_or_else(|_| absolutize_cli_path(&tablet_path, None, false)),
        )
    } else {
        None
    };

    let gui_unit_path = linux_gui_systemd_unit_path(env)?;
    let overlay_unit_path = linux_overlay_systemd_unit_path(env)?;
    let ref_unit_path = linux_ref_systemd_unit_path(env)?;
    let drop_unit_path = linux_drop_systemd_unit_path(env)?;
    let tablet_unit_path = linux_tablet_systemd_unit_path(env)?;
    let was_installed = unit_path.exists();
    let was_clipboard_installed = clipboard_unit_path.exists();
    let was_gui_installed = gui_unit_path.exists();
    let was_overlay_installed = overlay_unit_path.exists();
    let was_ref_installed = ref_unit_path.exists();
    let was_drop_installed = drop_unit_path.exists();
    let was_tablet_installed = tablet_unit_path.exists();
    if let Some(parent) = unit_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
    }

    let daemon_args = opts.to_daemon_args();
    let unit_text = render_systemd_unit(&SystemdUnitSpec::for_daemon(
        daemon_abs.clone(),
        daemon_args.clone(),
    ));
    fs::write(&unit_path, unit_text.as_bytes())
        .map_err(|e| format!("failed to write `{}`: {e}", unit_path.display()))?;

    let clipboard_args = opts.to_clipboard_args();
    if let Some(clip_bin) = &clipboard_abs {
        let clip_text = render_systemd_unit(&SystemdUnitSpec::for_clipboard(
            clip_bin.clone(),
            clipboard_args.clone(),
        ));
        fs::write(&clipboard_unit_path, clip_text.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", clipboard_unit_path.display()))?;
    } else if was_clipboard_installed {
        let _ = systemctl_user_run(runner, &["disable", "--now", CLIPBOARD_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&clipboard_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", clipboard_unit_path.display()))?;
    }
    if let Some(gui_bin) = &gui_abs {
        let gui_text = render_systemd_unit(&SystemdUnitSpec::for_gui(gui_bin.clone()));
        fs::write(&gui_unit_path, gui_text.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", gui_unit_path.display()))?;
    } else if was_gui_installed {
        let _ = systemctl_user_run(runner, &["disable", "--now", GUI_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&gui_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", gui_unit_path.display()))?;
    }
    if let Some(overlay_bin) = &overlay_abs {
        let overlay_text = render_systemd_unit(&SystemdUnitSpec::for_overlay(
            overlay_bin.clone(),
            clipboard_args.clone(),
        ));
        fs::write(&overlay_unit_path, overlay_text.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", overlay_unit_path.display()))?;
    } else if was_overlay_installed {
        let _ = systemctl_user_run(runner, &["disable", "--now", OVERLAY_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&overlay_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", overlay_unit_path.display()))?;
    }
    if let Some(ref_bin) = &ref_abs {
        let ref_text = render_systemd_unit(&SystemdUnitSpec::for_ref(
            ref_bin.clone(),
            clipboard_args.clone(),
        ));
        fs::write(&ref_unit_path, ref_text.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", ref_unit_path.display()))?;
    } else if was_ref_installed {
        let _ = systemctl_user_run(runner, &["disable", "--now", REF_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&ref_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", ref_unit_path.display()))?;
    }
    if let Some(drop_bin) = &drop_abs {
        let drop_text = render_systemd_unit(&SystemdUnitSpec::for_drop(
            drop_bin.clone(),
            clipboard_args.clone(),
        ));
        fs::write(&drop_unit_path, drop_text.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", drop_unit_path.display()))?;
    } else if was_drop_installed {
        let _ = systemctl_user_run(runner, &["disable", "--now", DROP_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&drop_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", drop_unit_path.display()))?;
    }
    if let Some(tablet_bin) = &tablet_abs {
        let tablet_text =
            render_systemd_unit(&SystemdUnitSpec::for_tablet(tablet_bin.clone(), clipboard_args));
        fs::write(&tablet_unit_path, tablet_text.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", tablet_unit_path.display()))?;
    } else if was_tablet_installed {
        let _ = systemctl_user_run(runner, &["disable", "--now", TABLET_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&tablet_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", tablet_unit_path.display()))?;
    }

    let reload_out = systemctl_user_run(runner, &["daemon-reload"])?;
    if !reload_out.success() {
        return Err(format!(
            "systemctl --user daemon-reload failed: {}",
            reload_out.combined_detail()
        ));
    }

    let enable_out = systemctl_user_run(runner, &["enable", "--now", SYSTEMD_UNIT_NAME])?;
    if !enable_out.success() {
        return Err(format!(
            "systemctl --user enable --now {SYSTEMD_UNIT_NAME} failed: {}",
            enable_out.combined_detail()
        ));
    }

    if clipboard_abs.is_some() {
        let clip_enable_out =
            systemctl_user_run(runner, &["enable", "--now", CLIPBOARD_SYSTEMD_UNIT_NAME])?;
        if !clip_enable_out.success() {
            return Err(format!(
                "systemctl --user enable --now {CLIPBOARD_SYSTEMD_UNIT_NAME} failed: {}",
                clip_enable_out.combined_detail()
            ));
        }
    }
    if gui_abs.is_some() {
        let gui_enable_out =
            systemctl_user_run(runner, &["enable", "--now", GUI_SYSTEMD_UNIT_NAME])?;
        if !gui_enable_out.success() {
            return Err(format!(
                "systemctl --user enable --now {GUI_SYSTEMD_UNIT_NAME} failed: {}",
                gui_enable_out.combined_detail()
            ));
        }
    }
    if overlay_abs.is_some() {
        let ov_enable_out =
            systemctl_user_run(runner, &["enable", "--now", OVERLAY_SYSTEMD_UNIT_NAME])?;
        if !ov_enable_out.success() {
            return Err(format!(
                "systemctl --user enable --now {OVERLAY_SYSTEMD_UNIT_NAME} failed: {}",
                ov_enable_out.combined_detail()
            ));
        }
    }
    for (enabled, unit_name) in [
        (ref_abs.is_some(), REF_SYSTEMD_UNIT_NAME),
        (drop_abs.is_some(), DROP_SYSTEMD_UNIT_NAME),
        (tablet_abs.is_some(), TABLET_SYSTEMD_UNIT_NAME),
    ] {
        if enabled {
            let res = systemctl_user_run(runner, &["enable", "--now", unit_name])?;
            if !res.success() {
                return Err(format!(
                    "systemctl --user enable --now {unit_name} failed: {}",
                    res.combined_detail()
                ));
            }
        }
    }

    if was_installed {
        let restart_out = systemctl_user_run(runner, &["restart", SYSTEMD_UNIT_NAME])?;
        if !restart_out.success() {
            return Err(format!(
                "systemctl --user restart {SYSTEMD_UNIT_NAME} failed: {}",
                restart_out.combined_detail()
            ));
        }
    }
    if clipboard_abs.is_some() && was_clipboard_installed && !was_installed {
        let restart_out = systemctl_user_run(runner, &["restart", CLIPBOARD_SYSTEMD_UNIT_NAME])?;
        if !restart_out.success() {
            return Err(format!(
                "systemctl --user restart {CLIPBOARD_SYSTEMD_UNIT_NAME} failed: {}",
                restart_out.combined_detail()
            ));
        }
    }
    if gui_abs.is_some() && was_gui_installed {
        let restart_out = systemctl_user_run(runner, &["restart", GUI_SYSTEMD_UNIT_NAME])?;
        if !restart_out.success() {
            return Err(format!(
                "systemctl --user restart {GUI_SYSTEMD_UNIT_NAME} failed: {}",
                restart_out.combined_detail()
            ));
        }
    }
    if overlay_abs.is_some() && was_overlay_installed {
        let restart_out = systemctl_user_run(runner, &["restart", OVERLAY_SYSTEMD_UNIT_NAME])?;
        if !restart_out.success() {
            return Err(format!(
                "systemctl --user restart {OVERLAY_SYSTEMD_UNIT_NAME} failed: {}",
                restart_out.combined_detail()
            ));
        }
    }
    for (should_restart, unit_name) in [
        (
            ref_abs.is_some() && was_ref_installed,
            REF_SYSTEMD_UNIT_NAME,
        ),
        (
            drop_abs.is_some() && was_drop_installed,
            DROP_SYSTEMD_UNIT_NAME,
        ),
    ] {
        if should_restart {
            let res = systemctl_user_run(runner, &["restart", unit_name])?;
            if !res.success() {
                return Err(format!(
                    "systemctl --user restart {unit_name} failed: {}",
                    res.combined_detail()
                ));
            }
        }
    }

    let _ = writeln!(out, "Wrote systemd user unit `{}`.", unit_path.display());
    let _ = writeln!(out, "Enabled and started `{SYSTEMD_UNIT_NAME}`.");
    if clipboard_abs.is_some() {
        let _ = writeln!(
            out,
            "Wrote systemd user unit `{}`.",
            clipboard_unit_path.display()
        );
        let _ = writeln!(out, "Enabled and started `{CLIPBOARD_SYSTEMD_UNIT_NAME}`.");
    }
    if gui_abs.is_some() {
        let _ = writeln!(
            out,
            "Wrote systemd user unit `{}`.",
            gui_unit_path.display()
        );
        let _ = writeln!(out, "Enabled and started `{GUI_SYSTEMD_UNIT_NAME}`.");
    }
    if overlay_abs.is_some() {
        let _ = writeln!(
            out,
            "Wrote systemd user unit `{}`.",
            overlay_unit_path.display()
        );
        let _ = writeln!(out, "Enabled and started `{OVERLAY_SYSTEMD_UNIT_NAME}`.");
    }
    if ref_abs.is_some() {
        let _ = writeln!(
            out,
            "Wrote systemd user unit `{}`.",
            ref_unit_path.display()
        );
        let _ = writeln!(out, "Enabled and started `{REF_SYSTEMD_UNIT_NAME}`.");
    }
    if drop_abs.is_some() {
        let _ = writeln!(
            out,
            "Wrote systemd user unit `{}`.",
            drop_unit_path.display()
        );
        let _ = writeln!(out, "Enabled and started `{DROP_SYSTEMD_UNIT_NAME}`.");
    }
    if tablet_abs.is_some() {
        let _ = writeln!(
            out,
            "Wrote systemd user unit `{}`.",
            tablet_unit_path.display()
        );
        let _ = writeln!(out, "Enabled and started `{TABLET_SYSTEMD_UNIT_NAME}`.");
    }
    if !daemon_args.is_empty() {
        let _ = writeln!(
            out,
            "Daemon options: {} (reinstall with `omniput service install ...` to change).",
            daemon_args.join(" ")
        );
    }
    Ok(())
}

pub(crate) fn uninstall_linux_service(
    env: &dyn EnvLookup,
    runner: &dyn CommandRunner,
    out: &mut dyn Write,
) -> Result<(), String> {
    let unit_path = linux_systemd_unit_path(env)?;
    let clipboard_unit_path = linux_clipboard_systemd_unit_path(env)?;
    let gui_unit_path = linux_gui_systemd_unit_path(env)?;
    let overlay_unit_path = linux_overlay_systemd_unit_path(env)?;
    let ref_unit_path = linux_ref_systemd_unit_path(env)?;
    let drop_unit_path = linux_drop_systemd_unit_path(env)?;
    let tablet_unit_path = linux_tablet_systemd_unit_path(env)?;
    for (path, unit_name) in [
        (&tablet_unit_path, TABLET_SYSTEMD_UNIT_NAME),
        (&drop_unit_path, DROP_SYSTEMD_UNIT_NAME),
        (&ref_unit_path, REF_SYSTEMD_UNIT_NAME),
        (&overlay_unit_path, OVERLAY_SYSTEMD_UNIT_NAME),
    ] {
        if path.exists() {
            let _ = systemctl_user_run(runner, &["disable", "--now", unit_name]);
            fs::remove_file(path)
                .map_err(|e| format!("failed to remove `{}`: {e}", path.display()))?;
        }
    }
    let gui_existed = gui_unit_path.exists();
    if gui_existed {
        let _ = systemctl_user_run(runner, &["disable", "--now", GUI_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&gui_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", gui_unit_path.display()))?;
    }
    let clipboard_existed = clipboard_unit_path.exists();
    if clipboard_existed {
        let _ = systemctl_user_run(runner, &["disable", "--now", CLIPBOARD_SYSTEMD_UNIT_NAME]);
        fs::remove_file(&clipboard_unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", clipboard_unit_path.display()))?;
    }

    let _ = systemctl_user_run(runner, &["disable", "--now", SYSTEMD_UNIT_NAME]);

    let existed = unit_path.exists();
    if existed {
        fs::remove_file(&unit_path)
            .map_err(|e| format!("failed to remove `{}`: {e}", unit_path.display()))?;
    }

    let reload_out = systemctl_user_run(runner, &["daemon-reload"])?;
    if !reload_out.success() {
        return Err(format!(
            "systemctl --user daemon-reload failed: {}",
            reload_out.combined_detail()
        ));
    }

    if existed {
        let _ = writeln!(
            out,
            "Removed `{}` and reloaded systemd.",
            unit_path.display()
        );
    }
    if clipboard_existed {
        let _ = writeln!(
            out,
            "Removed `{}` and reloaded systemd.",
            clipboard_unit_path.display()
        );
    }
    if !existed && !clipboard_existed {
        let _ = writeln!(
            out,
            "No systemd user unit found at `{}`.",
            unit_path.display()
        );
    }
    Ok(())
}

pub(crate) fn control_linux_service(
    action: &ServiceCommand,
    env: &dyn EnvLookup,
    runner: &dyn CommandRunner,
    ipc_probe: &dyn IpcProbe,
    endpoint: &IpcEndpoint,
    out: &mut dyn Write,
) -> Result<(), String> {
    let has_clipboard = linux_clipboard_systemd_unit_path(env)
        .map(|p| p.exists())
        .unwrap_or(false);
    let has_gui = linux_gui_systemd_unit_path(env)
        .map(|p| p.exists())
        .unwrap_or(false);
    let has_overlay = linux_overlay_systemd_unit_path(env)
        .map(|p| p.exists())
        .unwrap_or(false);
    let has_ref = linux_ref_systemd_unit_path(env)
        .map(|p| p.exists())
        .unwrap_or(false);
    let has_drop = linux_drop_systemd_unit_path(env)
        .map(|p| p.exists())
        .unwrap_or(false);
    let has_tablet = linux_tablet_systemd_unit_path(env)
        .map(|p| p.exists())
        .unwrap_or(false);
    match action {
        ServiceCommand::Start => {
            let res = systemctl_user_run(runner, &["start", SYSTEMD_UNIT_NAME])?;
            if !res.success() {
                return Err(format!(
                    "systemctl --user start {SYSTEMD_UNIT_NAME} failed: {}",
                    res.combined_detail()
                ));
            }
            let _ = writeln!(out, "Started `{SYSTEMD_UNIT_NAME}`.");
            if has_clipboard {
                let _ = writeln!(
                    out,
                    "Clipboard service `{CLIPBOARD_SYSTEMD_UNIT_NAME}` is managed alongside `{SYSTEMD_UNIT_NAME}`."
                );
            }
            for (enabled, unit_name) in [
                (has_gui, GUI_SYSTEMD_UNIT_NAME),
                (has_overlay, OVERLAY_SYSTEMD_UNIT_NAME),
                (has_ref, REF_SYSTEMD_UNIT_NAME),
                (has_drop, DROP_SYSTEMD_UNIT_NAME),
                (has_tablet, TABLET_SYSTEMD_UNIT_NAME),
            ] {
                if enabled {
                    let res = systemctl_user_run(runner, &["start", unit_name])?;
                    if !res.success() {
                        return Err(format!(
                            "systemctl --user start {unit_name} failed: {}",
                            res.combined_detail()
                        ));
                    }
                    let _ = writeln!(out, "Started `{unit_name}`.");
                }
            }
            Ok(())
        }
        ServiceCommand::Stop => {
            for (enabled, unit_name) in [
                (has_tablet, TABLET_SYSTEMD_UNIT_NAME),
                (has_drop, DROP_SYSTEMD_UNIT_NAME),
                (has_ref, REF_SYSTEMD_UNIT_NAME),
                (has_overlay, OVERLAY_SYSTEMD_UNIT_NAME),
                (has_gui, GUI_SYSTEMD_UNIT_NAME),
            ] {
                if enabled {
                    let res = systemctl_user_run(runner, &["stop", unit_name])?;
                    if !res.success() {
                        return Err(format!(
                            "systemctl --user stop {unit_name} failed: {}",
                            res.combined_detail()
                        ));
                    }
                    let _ = writeln!(out, "Stopped `{unit_name}`.");
                }
            }
            let res = systemctl_user_run(runner, &["stop", SYSTEMD_UNIT_NAME])?;
            if !res.success() {
                return Err(format!(
                    "systemctl --user stop {SYSTEMD_UNIT_NAME} failed: {}",
                    res.combined_detail()
                ));
            }
            let _ = writeln!(out, "Stopped `{SYSTEMD_UNIT_NAME}`.");
            Ok(())
        }
        ServiceCommand::Restart => {
            let res = systemctl_user_run(runner, &["restart", SYSTEMD_UNIT_NAME])?;
            if !res.success() {
                return Err(format!(
                    "systemctl --user restart {SYSTEMD_UNIT_NAME} failed: {}",
                    res.combined_detail()
                ));
            }
            let _ = writeln!(out, "Restarted `{SYSTEMD_UNIT_NAME}`.");
            for (enabled, unit_name) in [
                (has_gui, GUI_SYSTEMD_UNIT_NAME),
                (has_overlay, OVERLAY_SYSTEMD_UNIT_NAME),
                (has_ref, REF_SYSTEMD_UNIT_NAME),
                (has_drop, DROP_SYSTEMD_UNIT_NAME),
                (has_tablet, TABLET_SYSTEMD_UNIT_NAME),
            ] {
                if enabled {
                    let res = systemctl_user_run(runner, &["restart", unit_name])?;
                    if !res.success() {
                        return Err(format!(
                            "systemctl --user restart {unit_name} failed: {}",
                            res.combined_detail()
                        ));
                    }
                    let _ = writeln!(out, "Restarted `{unit_name}`.");
                }
            }
            Ok(())
        }
        ServiceCommand::Status => {
            let res = systemctl_user_run(runner, &["status", SYSTEMD_UNIT_NAME, "--no-pager"])?;
            let text = res.combined_detail();
            if !text.is_empty() {
                let _ = writeln!(out, "{text}");
            }
            for (enabled, unit_name) in [
                (has_clipboard, CLIPBOARD_SYSTEMD_UNIT_NAME),
                (has_gui, GUI_SYSTEMD_UNIT_NAME),
                (has_overlay, OVERLAY_SYSTEMD_UNIT_NAME),
                (has_ref, REF_SYSTEMD_UNIT_NAME),
                (has_drop, DROP_SYSTEMD_UNIT_NAME),
                (has_tablet, TABLET_SYSTEMD_UNIT_NAME),
            ] {
                if enabled {
                    let unit_res =
                        systemctl_user_run(runner, &["status", unit_name, "--no-pager"])?;
                    let unit_text = unit_res.combined_detail();
                    if !unit_text.is_empty() {
                        let _ = writeln!(out, "{unit_text}");
                    }
                }
            }
            write_ipc_and_clipboard_status(ipc_probe, endpoint, out);
            Ok(())
        }
        ServiceCommand::Install(_) | ServiceCommand::Uninstall => {
            unreachable!("handled by install/uninstall path")
        }
    }
}

pub(crate) fn run_service_command(
    action: ServiceCommand,
    ipc_override: Option<PathBuf>,
    endpoint: &IpcEndpoint,
    out: &mut dyn Write,
) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("cannot determine running executable path: {e}"))?;
    let env = ProcessEnv;
    let runner = SystemCommandRunner;
    let waiter = PlatformProcessWaiter;
    let probe = RealIpcProbe;

    #[cfg(target_os = "linux")]
    let _ = waiter;

    #[cfg(target_os = "windows")]
    {
        let ctx = WindowsServiceEnv {
            env: &env,
            runner: &runner,
            waiter: &waiter,
            ipc_probe: &probe,
        };
        match action {
            ServiceCommand::Install(args) => {
                let opts = DaemonInstallOptions::from_parts(ipc_override, &args);
                install_windows_service(&current_exe, opts, &ctx, &std::env::temp_dir(), out)
            }
            ServiceCommand::Uninstall => uninstall_windows_service(&ctx, out),
            other => control_windows_service(&other, &ctx, endpoint, out),
        }
    }

    #[cfg(target_os = "linux")]
    {
        match action {
            ServiceCommand::Install(args) => {
                let opts = DaemonInstallOptions::from_parts(ipc_override, &args);
                install_linux_service(&current_exe, opts, &env, &runner, out)
            }
            ServiceCommand::Uninstall => uninstall_linux_service(&env, &runner, out),
            other => control_linux_service(&other, &env, &runner, &probe, endpoint, out),
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (
            action,
            ipc_override,
            endpoint,
            out,
            current_exe,
            env,
            runner,
            waiter,
            probe,
        );
        Err("service management is only supported on Linux (systemd --user) and Windows (Task Scheduler)".to_string())
    }
}

/// Encodes task XML as the file bytes `schtasks /Create /XML` accepts:
/// UTF-16LE with a byte order mark.
fn encode_task_xml_file(xml: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + xml.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_file_is_utf16le_with_bom_and_declares_utf16() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task>é</Task>";
        let bytes = encode_task_xml_file(xml);
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let (pairs, rest) = bytes[2..].as_chunks::<2>();
        assert!(rest.is_empty());
        let units: Vec<u16> = pairs.iter().map(|&p| u16::from_le_bytes(p)).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), xml);
    }
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct MapEnv(HashMap<String, OsString>);
    impl MapEnv {
        fn new(pairs: &[(&str, &str)]) -> Self {
            Self(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), OsString::from(v)))
                    .collect(),
            )
        }
    }
    impl EnvLookup for MapEnv {
        fn get_var_os(&self, key: &str) -> Option<OsString> {
            self.0.get(key).cloned()
        }
    }

    struct MockRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        responses: Mutex<Vec<CommandOutput>>,
        default_ok: CommandOutput,
    }

    impl MockRunner {
        fn new(responses: Vec<CommandOutput>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses),
                default_ok: CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                },
            }
        }

        fn recorded(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run(&self, program: &str, args: &[String]) -> io::Result<CommandOutput> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_string(), args.to_vec()));
            let mut resp = self.responses.lock().unwrap();
            if resp.is_empty() {
                Ok(self.default_ok.clone())
            } else {
                Ok(resp.remove(0))
            }
        }
    }

    struct OkWaiter;
    impl ProcessWaiter for OkWaiter {
        fn wait_for_exit(&self, _exe_path: &Path, _timeout: Duration) -> io::Result<bool> {
            Ok(true)
        }
    }

    struct MockIpcProbe(Result<IpcStatusReport, String>);
    impl IpcProbe for MockIpcProbe {
        fn check_status(&self, _endpoint: &IpcEndpoint) -> Result<IpcStatusReport, String> {
            self.0.clone()
        }
    }

    fn ok_ipc(summary: &str, with_clipboard: bool) -> Result<IpcStatusReport, String> {
        let local_modules = if with_clipboard {
            vec![RegisteredModuleSummary {
                name: "clipboard".to_string(),
                protocol_version: 1,
                config_error_count: 0,
            }]
        } else {
            Vec::new()
        };
        Ok(IpcStatusReport {
            summary: summary.to_string(),
            network_capable: true,
            local_modules,
        })
    }

    fn temp_dir_for(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "omniput-svc-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn windows_task_xml_escapes_fields_and_sets_required_policies() {
        let opts = DaemonInstallOptions {
            name: Some("work & <home>".into()),
            config: Some(PathBuf::from(r"C:\Users\Alice & Bob\config.ctmt")),
            no_mdns: true,
            ..Default::default()
        };
        let args = opts.to_daemon_args();
        let spec = WindowsTaskSpec::for_daemon(
            r"CORP\a&b<user>".to_string(),
            PathBuf::from(r"C:\Program Files\omniput\omniput-daemon.exe"),
            &args,
        );
        let xml = render_windows_task_xml(&spec).unwrap();

        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<UserId>CORP\\a&amp;b&lt;user&gt;</UserId>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("<Count>3</Count>"));
        assert!(xml.contains(r"<Command>C:\Program Files\omniput\omniput-daemon.exe</Command>"));
        assert!(xml.contains("&amp;"));
        assert!(xml.contains("&lt;home&gt;"));
        assert!(xml.contains("--no-mdns"));
    }

    #[test]
    fn windows_clipboard_task_xml_uses_least_privilege_and_required_policies() {
        let opts = DaemonInstallOptions {
            ipc: Some(PathBuf::from(r"\\.\pipe\omniput-custom")),
            ..Default::default()
        };
        let clip_args = opts.to_clipboard_args();
        let spec = WindowsTaskSpec::for_clipboard(
            r"PC\alice".to_string(),
            PathBuf::from(r"C:\Program Files\omniput\omniput-clipboard.exe"),
            &clip_args,
        );
        let xml = render_windows_task_xml(&spec).unwrap();

        assert!(xml.contains("<Description>omniput clipboard sharing module</Description>"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<UserId>PC\\alice</UserId>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(!xml.contains("HighestAvailable"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("<Count>3</Count>"));
        assert!(xml.contains(r"<Command>C:\Program Files\omniput\omniput-clipboard.exe</Command>"));
        assert!(xml.contains(r"<Arguments>--ipc \\.\pipe\omniput-custom</Arguments>"));
    }

    #[test]
    fn windows_task_xml_omits_arguments_when_empty_and_rejects_control_chars() {
        let spec = WindowsTaskSpec::for_daemon(
            r"PC\alice".to_string(),
            PathBuf::from(r"C:\Program Files\omniput\omniput-daemon.exe"),
            &[],
        );
        let xml = render_windows_task_xml(&spec).unwrap();
        assert!(!xml.contains("<Arguments>"));

        let bad_spec = WindowsTaskSpec::for_daemon(
            "PC\\alice\x00".to_string(),
            PathBuf::from(r"C:\Program Files\omniput\omniput-daemon.exe"),
            &[],
        );
        assert!(render_windows_task_xml(&bad_spec).is_err());
    }

    #[test]
    fn windows_install_dir_is_under_program_files() {
        let env = MapEnv::new(&[("ProgramFiles", r"D:\Programs")]);
        assert_eq!(
            windows_install_dir(&env),
            PathBuf::from(r"D:\Programs").join("omniput")
        );
        assert_eq!(
            windows_install_dir(&MapEnv::new(&[])),
            PathBuf::from(r"C:\Program Files").join("omniput")
        );
    }

    #[test]
    fn linux_systemd_unit_renders_and_escapes_arguments() {
        let unit = render_systemd_unit(&SystemdUnitSpec::for_daemon(
            PathBuf::from("/opt/my omniput/omniput-daemon"),
            vec!["--name".into(), "my%pc \"1\"".into(), "--no-mdns".into()],
        ));
        assert!(unit.contains("PartOf=graphical-session.target"));
        assert!(unit.contains("After=graphical-session.target"));
        assert!(unit.contains("WantedBy=graphical-session.target"));
        assert!(unit.contains("StartLimitIntervalSec=120"));
        assert!(unit.contains("StartLimitBurst=25"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("RestartSec=2"));
        assert!(unit.contains(
            r#"ExecStart="/opt/my omniput/omniput-daemon" --name "my%%pc \"1\"" --no-mdns"#
        ));
    }

    #[test]
    fn linux_clipboard_systemd_unit_renders_with_daemon_dependency() {
        let unit = render_systemd_unit(&SystemdUnitSpec::for_clipboard(
            PathBuf::from("/usr/local/bin/omniput-clipboard"),
            vec!["--ipc".into(), "/tmp/my test.sock".into()],
        ));
        assert!(unit.contains("Description=omniput clipboard sharing module"));
        assert!(unit.contains("PartOf=omniput.service"));
        assert!(unit.contains("After=omniput.service"));
        assert!(unit.contains("WantedBy=omniput.service"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("RestartSec=2"));
        assert!(unit.contains("StartLimitIntervalSec=120"));
        assert!(unit.contains("StartLimitBurst=25"));
        assert!(
            unit.contains(
                r#"ExecStart=/usr/local/bin/omniput-clipboard --ipc "/tmp/my test.sock""#
            )
        );
    }

    #[test]
    fn linux_service_install_reinstall_and_uninstall_command_sequences() {
        let root = temp_dir_for("linux-svc");
        let bin_dir = root.join("bin");
        let xdg_dir = root.join("xdg");
        fs::create_dir_all(&bin_dir).unwrap();
        let cli_bin = bin_dir.join("omniput");
        let daemon_bin = bin_dir.join("omniput-daemon");
        let clipboard_bin = bin_dir.join("omniput-clipboard");
        fs::write(&cli_bin, b"cli").unwrap();
        fs::write(&daemon_bin, b"daemon").unwrap();
        fs::write(&clipboard_bin, b"clipboard").unwrap();

        let env = MapEnv::new(&[
            ("XDG_CONFIG_HOME", xdg_dir.to_str().unwrap()),
            ("HOME", root.join("home").to_str().unwrap()),
        ]);

        // Fresh install: writes both units, daemon-reload, enable --now both
        let runner = MockRunner::new(Vec::new());
        let mut out = Vec::new();
        install_linux_service(
            &cli_bin,
            DaemonInstallOptions {
                name: Some("laptop".into()),
                ..Default::default()
            },
            &env,
            &runner,
            &mut out,
        )
        .unwrap();

        let unit_file = xdg_dir.join("systemd/user/omniput.service");
        let clip_unit_file = xdg_dir.join("systemd/user/omniput-clipboard.service");
        assert!(unit_file.exists());
        assert!(clip_unit_file.exists());
        let unit_text = fs::read_to_string(&unit_file).unwrap();
        assert!(unit_text.contains("omniput-daemon --name laptop"));
        let clip_unit_text = fs::read_to_string(&clip_unit_file).unwrap();
        assert!(clip_unit_text.contains("omniput-clipboard"));
        assert!(clip_unit_text.contains("PartOf=omniput.service"));
        assert!(clip_unit_text.contains("After=omniput.service"));
        assert!(clip_unit_text.contains("WantedBy=omniput.service"));

        let calls = runner.recorded();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            (
                "systemctl".into(),
                vec!["--user".into(), "daemon-reload".into()]
            )
        );
        assert_eq!(
            calls[1],
            (
                "systemctl".into(),
                vec![
                    "--user".into(),
                    "enable".into(),
                    "--now".into(),
                    "omniput.service".into()
                ]
            )
        );
        assert_eq!(
            calls[2],
            (
                "systemctl".into(),
                vec![
                    "--user".into(),
                    "enable".into(),
                    "--now".into(),
                    "omniput-clipboard.service".into()
                ]
            )
        );

        // Reinstall: also restarts omniput.service to pick up new options
        let runner2 = MockRunner::new(Vec::new());
        install_linux_service(
            &cli_bin,
            DaemonInstallOptions {
                name: Some("renamed".into()),
                ..Default::default()
            },
            &env,
            &runner2,
            &mut Vec::new(),
        )
        .unwrap();
        let unit_text2 = fs::read_to_string(&unit_file).unwrap();
        assert!(unit_text2.contains("--name renamed"));
        let calls2 = runner2.recorded();
        assert_eq!(calls2.len(), 4);
        assert_eq!(
            calls2[3],
            (
                "systemctl".into(),
                vec!["--user".into(), "restart".into(), "omniput.service".into()]
            )
        );

        // Status checks systemctl for both units + IPC probe
        let runner_status = MockRunner::new(vec![
            CommandOutput {
                status_code: Some(0),
                stdout: "● omniput.service - active (running)".into(),
                stderr: String::new(),
            },
            CommandOutput {
                status_code: Some(0),
                stdout: "● omniput-clipboard.service - active (running)".into(),
                stderr: String::new(),
            },
        ]);
        let mut st_out = Vec::new();
        control_linux_service(
            &ServiceCommand::Status,
            &env,
            &runner_status,
            &MockIpcProbe(ok_ipc("answering (device=renamed)", true)),
            &IpcEndpoint::from_path("/tmp/test.sock"),
            &mut st_out,
        )
        .unwrap();
        let st_str = String::from_utf8(st_out).unwrap();
        assert!(st_str.contains("omniput.service - active (running)"));
        assert!(st_str.contains("omniput-clipboard.service - active (running)"));
        assert!(st_str.contains("IPC (/tmp/test.sock): answering (device=renamed)"));
        assert!(st_str.contains("Clipboard module: registered (v1)"));

        // Reinstall with --no-clipboard disables and removes omniput-clipboard.service
        let runner_noclip = MockRunner::new(Vec::new());
        install_linux_service(
            &cli_bin,
            DaemonInstallOptions {
                name: Some("renamed".into()),
                no_clipboard: true,
                ..Default::default()
            },
            &env,
            &runner_noclip,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(unit_file.exists());
        assert!(!clip_unit_file.exists());
        assert!(runner_noclip.recorded().iter().any(|c| {
            c.1 == vec![
                "--user".to_string(),
                "disable".to_string(),
                "--now".to_string(),
                "omniput-clipboard.service".to_string(),
            ]
        }));

        // Uninstall with both present removes both
        install_linux_service(
            &cli_bin,
            DaemonInstallOptions::default(),
            &env,
            &MockRunner::new(Vec::new()),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(clip_unit_file.exists());
        let runner3 = MockRunner::new(Vec::new());
        uninstall_linux_service(&env, &runner3, &mut Vec::new()).unwrap();
        assert!(!unit_file.exists());
        assert!(!clip_unit_file.exists());
        let calls3 = runner3.recorded();
        assert_eq!(calls3.len(), 3);
        assert_eq!(
            calls3[0],
            (
                "systemctl".into(),
                vec![
                    "--user".into(),
                    "disable".into(),
                    "--now".into(),
                    "omniput-clipboard.service".into()
                ]
            )
        );
        assert_eq!(
            calls3[1],
            (
                "systemctl".into(),
                vec![
                    "--user".into(),
                    "disable".into(),
                    "--now".into(),
                    "omniput.service".into()
                ]
            )
        );
        assert_eq!(
            calls3[2],
            (
                "systemctl".into(),
                vec!["--user".into(), "daemon-reload".into()]
            )
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_service_install_control_and_uninstall_sequences() {
        let root = temp_dir_for("win-svc");
        let prog_files = root.join("ProgramFiles");
        let install_dir = prog_files.join("omniput");
        let tmp_dir = root.join("tmp");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&tmp_dir).unwrap();

        let cli = install_dir.join("omniput.exe");
        for exe in ["omniput.exe", "omniput-daemon.exe", "omniput-clipboard.exe"] {
            fs::write(install_dir.join(exe), b"bytes").unwrap();
        }

        let env = MapEnv::new(&[
            ("ProgramFiles", prog_files.to_str().unwrap()),
            ("USERDOMAIN", "WORKGROUP"),
            ("USERNAME", "alice"),
        ]);
        let runner = MockRunner::new(Vec::new());
        let waiter = OkWaiter;
        let ctx = WindowsServiceEnv {
            env: &env,
            runner: &runner,
            waiter: &waiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };

        install_windows_service(
            &cli,
            DaemonInstallOptions {
                name: Some("desktop".into()),
                ..Default::default()
            },
            &ctx,
            &tmp_dir,
            &mut Vec::new(),
        )
        .unwrap();

        let calls = runner.recorded();
        assert_eq!(calls.len(), 21);
        assert_eq!(calls[0].1, vec!["/End", "/TN", "Omniput Tablet"]);
        assert_eq!(calls[1].1, vec!["/End", "/TN", "Omniput Drop"]);
        assert_eq!(calls[2].1, vec!["/End", "/TN", "Omniput Ref"]);
        assert_eq!(calls[3].1, vec!["/End", "/TN", "Omniput Overlay"]);
        assert_eq!(calls[4].1, vec!["/End", "/TN", "Omniput GUI"]);
        assert_eq!(calls[5].1, vec!["/End", "/TN", "Omniput Clipboard"]);
        assert_eq!(calls[6].1, vec!["/End", "/TN", "Omniput"]);
        assert_eq!(calls[7].1[0], "/Create");
        assert!(calls[7].1.contains(&"Omniput".to_string()));
        assert_eq!(calls[8].1[0], "/Create");
        assert!(calls[8].1.contains(&"Omniput Clipboard".to_string()));
        assert_eq!(calls[9].1, vec!["/Query", "/TN", "Omniput GUI"]);
        assert_eq!(calls[10].1, vec!["/Delete", "/TN", "Omniput GUI", "/F"]);
        assert_eq!(calls[11].1, vec!["/Query", "/TN", "Omniput Overlay"]);
        assert_eq!(calls[12].1, vec!["/Delete", "/TN", "Omniput Overlay", "/F"]);
        assert_eq!(calls[13].1, vec!["/Query", "/TN", "Omniput Ref"]);
        assert_eq!(calls[14].1, vec!["/Delete", "/TN", "Omniput Ref", "/F"]);
        assert_eq!(calls[15].1, vec!["/Query", "/TN", "Omniput Drop"]);
        assert_eq!(calls[16].1, vec!["/Delete", "/TN", "Omniput Drop", "/F"]);
        assert_eq!(calls[17].1, vec!["/Query", "/TN", "Omniput Tablet"]);
        assert_eq!(calls[18].1, vec!["/Delete", "/TN", "Omniput Tablet", "/F"]);
        assert_eq!(calls[19].1, vec!["/Run", "/TN", "Omniput"]);
        assert_eq!(calls[20].1, vec!["/Run", "/TN", "Omniput Clipboard"]);

        // Start / Stop / Restart cover both tasks when registered
        let runner_ctl = MockRunner::new(Vec::new());
        let ctx_ctl = WindowsServiceEnv {
            env: &env,
            runner: &runner_ctl,
            waiter: &waiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };
        let ep = IpcEndpoint::from_path(r"\\.\pipe\omniput-ipc-alice");
        control_windows_service(&ServiceCommand::Start, &ctx_ctl, &ep, &mut Vec::new()).unwrap();
        control_windows_service(&ServiceCommand::Stop, &ctx_ctl, &ep, &mut Vec::new()).unwrap();
        control_windows_service(&ServiceCommand::Restart, &ctx_ctl, &ep, &mut Vec::new()).unwrap();
        let ctl_calls = runner_ctl.recorded();
        for expected in [
            vec!["/Run", "/TN", "Omniput"],
            vec!["/Run", "/TN", "Omniput Clipboard"],
            vec!["/End", "/TN", "Omniput"],
            vec!["/End", "/TN", "Omniput Clipboard"],
        ] {
            assert!(ctl_calls.iter().any(|c| c.1 == expected), "{expected:?}");
        }

        // Status queries both tasks + reports clipboard module registration from core IPC
        let runner_st = MockRunner::new(vec![
            CommandOutput {
                status_code: Some(0),
                stdout: "TaskName: \\Omniput\nStatus: Running\n".into(),
                stderr: String::new(),
            },
            CommandOutput {
                status_code: Some(0),
                stdout: "TaskName: \\Omniput Clipboard\nStatus: Running\n".into(),
                stderr: String::new(),
            },
        ]);
        let ctx_st = WindowsServiceEnv {
            env: &env,
            runner: &runner_st,
            waiter: &waiter,
            ipc_probe: &MockIpcProbe(ok_ipc("answering (device=desktop)", true)),
        };
        let mut st_out = Vec::new();
        control_windows_service(&ServiceCommand::Status, &ctx_st, &ep, &mut st_out).unwrap();
        let st_str = String::from_utf8(st_out).unwrap();
        assert!(st_str.contains("Task `Omniput`:"));
        assert!(st_str.contains("Task `Omniput Clipboard`:"));
        assert!(
            st_str.contains("IPC (\\\\.\\pipe\\omniput-ipc-alice): answering (device=desktop)")
        );
        assert!(st_str.contains("Clipboard module: registered (v1)"));

        // Reinstalling for another account with --no-clipboard registers the
        // daemon for that account and drops the clipboard task, never a file.
        let runner_noclip = MockRunner::new(Vec::new());
        let ctx_noclip = WindowsServiceEnv {
            env: &env,
            runner: &runner_noclip,
            waiter: &waiter,
            ipc_probe: &MockIpcProbe(ok_ipc("answering (device=desktop)", false)),
        };
        install_windows_service(
            &cli,
            DaemonInstallOptions {
                no_clipboard: true,
                user: Some("S-1-5-21-1-2-3-1001".into()),
                ..Default::default()
            },
            &ctx_noclip,
            &tmp_dir,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(install_dir.join("omniput-clipboard.exe").exists());
        assert!(
            runner_noclip
                .recorded()
                .iter()
                .any(|c| c.1 == vec!["/Delete", "/TN", "Omniput Clipboard", "/F"])
        );

        // Uninstall removes the tasks and leaves the files to the installer.
        let runner_un = MockRunner::new(Vec::new());
        let ctx_un = WindowsServiceEnv {
            env: &env,
            runner: &runner_un,
            waiter: &waiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };
        uninstall_windows_service(&ctx_un, &mut Vec::new()).unwrap();
        assert!(install_dir.join("omniput-daemon.exe").exists());
        let un_calls = runner_un.recorded();
        for expected in [
            vec!["/Delete", "/TN", "Omniput Clipboard", "/F"],
            vec!["/Delete", "/TN", "Omniput", "/F"],
        ] {
            assert!(un_calls.iter().any(|c| c.1 == expected), "{expected:?}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_service_install_refuses_binaries_outside_the_install_dir() {
        let root = temp_dir_for("win-svc-outside");
        let elsewhere = root.join("Downloads");
        fs::create_dir_all(&elsewhere).unwrap();
        for exe in ["omniput.exe", "omniput-daemon.exe", "omniput-clipboard.exe"] {
            fs::write(elsewhere.join(exe), b"bytes").unwrap();
        }
        let env = MapEnv::new(&[
            ("ProgramFiles", root.join("ProgramFiles").to_str().unwrap()),
            ("USERNAME", "alice"),
        ]);
        let runner = MockRunner::new(Vec::new());
        let ctx = WindowsServiceEnv {
            env: &env,
            runner: &runner,
            waiter: &OkWaiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };
        let err = install_windows_service(
            &elsewhere.join("omniput.exe"),
            DaemonInstallOptions::default(),
            &ctx,
            &root,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(err.contains("MSI installer"), "{err}");
        assert!(runner.recorded().is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_task_xml_uses_the_given_account() {
        let xml = render_windows_task_xml(&WindowsTaskSpec::for_daemon(
            "S-1-5-21-1-2-3-1001".into(),
            PathBuf::from(r"C:\Program Files\omniput\omniput-daemon.exe"),
            &[],
        ))
        .unwrap();
        assert_eq!(
            xml.matches("<UserId>S-1-5-21-1-2-3-1001</UserId>").count(),
            2
        );
    }

    #[test]
    fn windows_quote_arg_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_arg("simple"), "simple");
        assert_eq!(
            quote_windows_arg(r"C:\Program Files\omniput\"),
            r#""C:\Program Files\omniput\\""#
        );
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }

    #[test]
    fn windows_stop_terminates_unmanaged_gui_process_even_when_task_absent() {
        struct StubbornGuiWaiter {
            terminated: Mutex<Vec<PathBuf>>,
        }
        impl ProcessWaiter for StubbornGuiWaiter {
            fn wait_for_exit(&self, exe_path: &Path, _timeout: Duration) -> io::Result<bool> {
                let is_gui = exe_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("omniput-gui.exe"));
                if !is_gui {
                    return Ok(true);
                }
                let done = self
                    .terminated
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|p| p == exe_path);
                Ok(done)
            }

            fn terminate_matching(&self, exe_path: &Path) -> io::Result<usize> {
                self.terminated.lock().unwrap().push(exe_path.to_path_buf());
                Ok(1)
            }
        }

        let root = temp_dir_for("win-stop-unmanaged-gui");
        let pf = root.join("ProgramFiles");
        let install_dir = pf.join("omniput");
        fs::create_dir_all(&install_dir).unwrap();
        let gui_exe = install_dir.join("omniput-gui.exe");
        fs::write(&gui_exe, b"gui").unwrap();

        let env = MapEnv::new(&[("ProgramFiles", pf.to_str().unwrap())]);
        // Only the core daemon task exists; all optional tasks (including GUI)
        // report not-found on /Query.
        let not_found = CommandOutput {
            status_code: Some(1),
            stdout: String::new(),
            stderr: "ERROR: The system cannot find the file specified.".to_string(),
        };
        let ok = CommandOutput {
            status_code: Some(0),
            stdout: "SUCCESS".to_string(),
            stderr: String::new(),
        };
        let runner = MockRunner::new(vec![
            not_found.clone(), // Query Drop
            not_found.clone(), // Query Ref
            not_found.clone(), // Query Overlay
            not_found.clone(), // Query Gui
            not_found,         // Query Clipboard
            ok,                // End Omniput
        ]);
        let waiter = StubbornGuiWaiter {
            terminated: Mutex::new(Vec::new()),
        };
        let ctx = WindowsServiceEnv {
            env: &env,
            runner: &runner,
            waiter: &waiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };
        let endpoint = IpcEndpoint::from_path(PathBuf::from(r"\\.\pipe\omniput-test"));

        control_windows_service(&ServiceCommand::Stop, &ctx, &endpoint, &mut Vec::new()).unwrap();

        let terminated = waiter.terminated.lock().unwrap();
        assert_eq!(terminated.as_slice(), &[gui_exe]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_install_selects_lan_daemon_when_present_and_local_when_absent() {
        struct XmlCaptureRunner {
            captured_xml: Mutex<Vec<String>>,
        }
        impl CommandRunner for XmlCaptureRunner {
            fn run(&self, _program: &str, args: &[String]) -> io::Result<CommandOutput> {
                if let Some(pos) = args.iter().position(|a| a == "/XML")
                    && let Some(path) = args.get(pos + 1)
                    && let Ok(bytes) = fs::read(path)
                {
                    let units: Vec<u16> = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .skip(1) // skip UTF-16LE BOM
                        .map(|c| u16::from_le_bytes(*c))
                        .collect();
                    if let Ok(xml) = String::from_utf16(&units) {
                        self.captured_xml.lock().unwrap().push(xml);
                    }
                }
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: "SUCCESS".to_string(),
                    stderr: String::new(),
                })
            }
        }

        let root = temp_dir_for("win-daemon-select");
        let pf = root.join("ProgramFiles");
        let install_dir = pf.join("omniput");
        let tmp = root.join("tmp");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&tmp).unwrap();

        let cli_exe = install_dir.join("omniput.exe");
        let local_daemon = install_dir.join("omniput-daemon.exe");
        let lan_daemon = install_dir.join("omniput-daemon-lan.exe");
        fs::write(&cli_exe, b"cli").unwrap();
        fs::write(&local_daemon, b"local").unwrap();

        let env = MapEnv::new(&[
            ("ProgramFiles", pf.to_str().unwrap()),
            ("USERDOMAIN", "WORKGROUP"),
            ("USERNAME", "alice"),
        ]);
        let opts = DaemonInstallOptions {
            no_clipboard: true,
            ..Default::default()
        };

        // 1. Local-only install (no omniput-daemon-lan.exe): registers omniput-daemon.exe.
        let runner_local = XmlCaptureRunner {
            captured_xml: Mutex::new(Vec::new()),
        };
        let ctx_local = WindowsServiceEnv {
            env: &env,
            runner: &runner_local,
            waiter: &OkWaiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };
        install_windows_service(&cli_exe, opts.clone(), &ctx_local, &tmp, &mut Vec::new()).unwrap();
        let xml_local = runner_local.captured_xml.lock().unwrap().join("\n");
        assert!(
            xml_local.contains("omniput-daemon.exe</Command>"),
            "expected local daemon in XML, got: {xml_local}"
        );
        assert!(!xml_local.contains("omniput-daemon-lan.exe"));

        // 2. LAN Sharing installed (omniput-daemon-lan.exe present): registers omniput-daemon-lan.exe.
        fs::write(&lan_daemon, b"lan").unwrap();
        let runner_lan = XmlCaptureRunner {
            captured_xml: Mutex::new(Vec::new()),
        };
        let ctx_lan = WindowsServiceEnv {
            env: &env,
            runner: &runner_lan,
            waiter: &OkWaiter,
            ipc_probe: &MockIpcProbe(Err("not running".into())),
        };
        install_windows_service(&cli_exe, opts, &ctx_lan, &tmp, &mut Vec::new()).unwrap();
        let xml_lan = runner_lan.captured_xml.lock().unwrap().join("\n");
        assert!(
            xml_lan.contains("omniput-daemon-lan.exe</Command>"),
            "expected LAN daemon in XML, got: {xml_lan}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ipc_status_local_only_omits_missing_clipboard_warning() {
        struct LocalOnlyProbe;
        impl IpcProbe for LocalOnlyProbe {
            fn check_status(&self, _endpoint: &IpcEndpoint) -> Result<IpcStatusReport, String> {
                Ok(IpcStatusReport {
                    summary: "answering (device=desktop, mode=local-only)".to_string(),
                    network_capable: false,
                    local_modules: Vec::new(),
                })
            }
        }
        let ep = IpcEndpoint::from_path(PathBuf::from(r"\\.\pipe\omniput-test"));
        let mut out = Vec::new();
        write_ipc_and_clipboard_status(&LocalOnlyProbe, &ep, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("mode=local-only"));
        assert!(!text.contains("Clipboard module"));
    }
}
