#![allow(dead_code)]

//! Self-update command (`omniput update <DIR|FILE...>`).
//!
//! - **Windows:** validates that the supplied directory or file paths contain
//!   genuine `omniput.exe`, `omniput-daemon.exe`, and `omniput-clipboard.exe`
//!   (unless `--no-clipboard`) PE executables carrying matching build-time
//!   embedded markers, elevates via UAC, stops both scheduled tasks (`Omniput`
//!   and `Omniput Clipboard`), waits for `omniput-daemon.exe` and
//!   `omniput-clipboard.exe` to exit, replaces all files atomically per file via
//!   same-directory staging and rename while keeping `.old` backups, starts both
//!   tasks, and removes `.old` once the new daemon answers on IPC and the
//!   `clipboard` module is registered with core (or stops both tasks, restores
//!   all `.old` binaries, and restarts the previous tasks on failure).
//! - **Linux:** prints package-manager / local-build guidance and service
//!   restart commands without modifying any files.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use omniput_ipc::IpcEndpoint;

use crate::service::{
    CommandRunner, IpcProbe, IpcStatusReport, ProcessWaiter, WINDOWS_CLIPBOARD_TASK_NAME,
    WINDOWS_GUI_TASK_NAME, WINDOWS_TASK_NAME,
};
#[cfg(not(target_os = "linux"))]
use crate::service::{
    InstallScope, PlatformProcessWaiter, ProcessEnv, RealIpcProbe, SystemCommandRunner,
    windows_install_dir,
};

const UPDATE_EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const UPDATE_IPC_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const UPDATE_IPC_POLL_INTERVAL: Duration = Duration::from_millis(200);

const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002;
const IMAGE_FILE_DLL: u16 = 0x2000;
const PE32_MAGIC: u16 = 0x010b;
const PE32_PLUS_MAGIC: u16 = 0x020b;
const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;

const MARKER_LEN: usize = 64;
const MARKER_XOR_KEY: u8 = 0xA5;
// "OMNIPUT_BIN_V1\x00\x01" XORed with 0xA5 so the validator itself never embeds
// the literal magic header in `.rdata`.
const MARKER_MAGIC_XORED: [u8; 16] = [
    b'O' ^ MARKER_XOR_KEY,
    b'M' ^ MARKER_XOR_KEY,
    b'N' ^ MARKER_XOR_KEY,
    b'I' ^ MARKER_XOR_KEY,
    b'P' ^ MARKER_XOR_KEY,
    b'U' ^ MARKER_XOR_KEY,
    b'T' ^ MARKER_XOR_KEY,
    b'_' ^ MARKER_XOR_KEY,
    b'B' ^ MARKER_XOR_KEY,
    b'I' ^ MARKER_XOR_KEY,
    b'N' ^ MARKER_XOR_KEY,
    b'_' ^ MARKER_XOR_KEY,
    b'V' ^ MARKER_XOR_KEY,
    b'1' ^ MARKER_XOR_KEY,
    MARKER_XOR_KEY,
    0x01 ^ MARKER_XOR_KEY,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinaryKind {
    Cli,
    Daemon,
    Clipboard,
    Gui,
}

impl BinaryKind {
    const fn marker_byte(self) -> u8 {
        match self {
            Self::Cli => b'C',
            Self::Daemon => b'D',
            Self::Clipboard => b'L',
            Self::Gui => b'G',
        }
    }

    const fn expected_pe_subsystem(self) -> u16 {
        match self {
            Self::Cli => IMAGE_SUBSYSTEM_WINDOWS_CUI,
            Self::Daemon | Self::Clipboard | Self::Gui => IMAGE_SUBSYSTEM_WINDOWS_GUI,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Cli => "omniput.exe (CLI)",
            Self::Daemon => "omniput-daemon.exe (daemon)",
            Self::Clipboard => "omniput-clipboard.exe (clipboard)",
            Self::Gui => "omniput-gui.exe (GUI)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedBinary {
    pub(crate) path: PathBuf,
    pub(crate) kind: BinaryKind,
    pub(crate) version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdateBundle {
    pub(crate) cli: VerifiedBinary,
    pub(crate) daemon: VerifiedBinary,
    pub(crate) clipboard: Option<VerifiedBinary>,
    pub(crate) gui: Option<VerifiedBinary>,
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn fnv1a_32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in data {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn parse_pe_subsystem(bytes: &[u8]) -> Result<u16, String> {
    if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
        return Err("not a Windows PE executable (missing MZ header)".to_string());
    }
    let e_lfanew =
        read_u32_le(bytes, 0x3c).ok_or_else(|| "truncated DOS header".to_string())? as usize;
    let pe_sig = bytes
        .get(e_lfanew..e_lfanew.saturating_add(4))
        .ok_or_else(|| "invalid PE header offset".to_string())?;
    if pe_sig != b"PE\0\0" {
        return Err("not a Windows PE executable (missing PE signature)".to_string());
    }

    let coff_off = e_lfanew + 4;
    let size_of_opt = read_u16_le(bytes, coff_off + 16)
        .ok_or_else(|| "truncated COFF header".to_string())? as usize;
    let characteristics = read_u16_le(bytes, coff_off + 18)
        .ok_or_else(|| "truncated COFF characteristics".to_string())?;

    if characteristics & IMAGE_FILE_EXECUTABLE_IMAGE == 0 {
        return Err("PE file is not marked executable".to_string());
    }
    if characteristics & IMAGE_FILE_DLL != 0 {
        return Err("PE file is a DLL, not an executable".to_string());
    }

    let opt_off = coff_off + 20;
    if size_of_opt < 70 || bytes.len() < opt_off + size_of_opt {
        return Err("truncated PE optional header".to_string());
    }
    let opt_magic = read_u16_le(bytes, opt_off)
        .ok_or_else(|| "missing PE optional header magic".to_string())?;
    if opt_magic != PE32_MAGIC && opt_magic != PE32_PLUS_MAGIC {
        return Err(format!(
            "unsupported PE optional header magic 0x{opt_magic:04x}"
        ));
    }

    // Subsystem sits at offset 68 in both PE32 and PE32+ optional headers.
    read_u16_le(bytes, opt_off + 68).ok_or_else(|| "missing PE subsystem field".to_string())
}

fn find_embedded_markers(bytes: &[u8]) -> Vec<(BinaryKind, String)> {
    let mut magic = [0u8; 16];
    for (i, b) in MARKER_MAGIC_XORED.iter().enumerate() {
        magic[i] = b ^ MARKER_XOR_KEY;
    }

    let mut found = Vec::new();
    let mut i = 0usize;
    while i + MARKER_LEN <= bytes.len() {
        if let Some(rel) = bytes[i..].windows(16).position(|w| w == magic) {
            let pos = i + rel;
            if pos + MARKER_LEN > bytes.len() {
                break;
            }
            let chunk = &bytes[pos..pos + MARKER_LEN];
            let expected_hash = fnv1a_32(&chunk[..60]).to_be_bytes();
            if chunk[60..64] == expected_hash {
                let kind = match chunk[16] {
                    b'C' => Some(BinaryKind::Cli),
                    b'D' => Some(BinaryKind::Daemon),
                    b'L' => Some(BinaryKind::Clipboard),
                    b'G' => Some(BinaryKind::Gui),
                    _ => None,
                };
                let ver_len = chunk[17] as usize;
                if let Some(k) = kind
                    && ver_len <= 42
                    && let Ok(ver) = std::str::from_utf8(&chunk[18..18 + ver_len])
                {
                    found.push((k, ver.to_string()));
                }
            }
            i = pos + 1;
        } else {
            break;
        }
    }
    found
}

/// Validates that `bytes` represent an omniput Windows PE binary (`omniput.exe`,
/// `omniput-daemon.exe`, or `omniput-clipboard.exe`), verifying PE headers,
/// subsystem, and the build-time embedded binary marker + checksum.
pub(crate) fn inspect_omniput_pe_bytes(
    path: &Path,
    bytes: &[u8],
) -> Result<VerifiedBinary, String> {
    let subsystem =
        parse_pe_subsystem(bytes).map_err(|e| format!("`{}` rejected: {e}", path.display()))?;
    let markers = find_embedded_markers(bytes);
    if markers.is_empty() {
        return Err(format!(
            "`{}` rejected: missing omniput build-time binary marker",
            path.display()
        ));
    }

    let first_kind = markers[0].0;
    if markers.iter().any(|(k, _)| *k != first_kind) {
        return Err(format!(
            "`{}` rejected: conflicting omniput binary markers found",
            path.display()
        ));
    }

    if subsystem != first_kind.expected_pe_subsystem() {
        return Err(format!(
            "`{}` rejected: PE subsystem ({subsystem}) does not match {}",
            path.display(),
            first_kind.label()
        ));
    }

    Ok(VerifiedBinary {
        path: path.to_path_buf(),
        kind: first_kind,
        version: markers[0].1.clone(),
    })
}

pub(crate) fn inspect_omniput_pe_file(path: &Path) -> Result<VerifiedBinary, String> {
    let bytes = fs::read(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    inspect_omniput_pe_bytes(path, &bytes)
}

fn expect_binary_in_dir(
    dir: &Path,
    filename: &str,
    expected: BinaryKind,
) -> Result<VerifiedBinary, String> {
    let p = dir.join(filename);
    if !p.exists() {
        return Err(format!(
            "missing `{}` in update directory `{}`",
            p.display(),
            dir.display()
        ));
    }
    let verified = inspect_omniput_pe_file(&p)?;
    if verified.kind != expected {
        return Err(format!(
            "`{}` has marker for {}, expected {}",
            p.display(),
            verified.kind.label(),
            expected.label()
        ));
    }
    Ok(verified)
}

/// Resolves `omniput update [--no-clipboard] <DIR|FILE...>` inputs into a
/// validated [`UpdateBundle`].
///
/// Accepts either:
/// - A single directory path containing `omniput.exe`, `omniput-daemon.exe`,
///   and `omniput-clipboard.exe` (unless `--no-clipboard`).
/// - Explicit binary paths in any order (3 files normally, or 2 files with
///   `--no-clipboard`).
pub(crate) fn resolve_update_bundle(
    paths: &[PathBuf],
    no_clipboard: bool,
    include_gui: bool,
) -> Result<UpdateBundle, String> {
    if paths.len() == 1 {
        let single = &paths[0];
        if single.is_dir() {
            let cli = expect_binary_in_dir(single, "omniput.exe", BinaryKind::Cli)?;
            let daemon = expect_binary_in_dir(single, "omniput-daemon.exe", BinaryKind::Daemon)?;
            let clipboard = if no_clipboard {
                None
            } else {
                Some(expect_binary_in_dir(
                    single,
                    "omniput-clipboard.exe",
                    BinaryKind::Clipboard,
                )?)
            };
            let gui = if include_gui {
                Some(expect_binary_in_dir(
                    single,
                    "omniput-gui.exe",
                    BinaryKind::Gui,
                )?)
            } else {
                None
            };
            return Ok(UpdateBundle {
                cli,
                daemon,
                clipboard,
                gui,
            });
        }
        if !single.exists() {
            return Err(format!("update path `{}` does not exist", single.display()));
        }
        return Err(
            "pass a directory containing omniput.exe, omniput-daemon.exe, and omniput-clipboard.exe \
             (plus omniput-gui.exe with --gui), or pass the binary paths explicitly"
                .to_string(),
        );
    }

    let expected_count = 2 + usize::from(!no_clipboard) + usize::from(include_gui);
    if paths.len() != expected_count {
        return Err(format!(
            "expected 1 directory or {expected_count} binary files, got {}",
            paths.len()
        ));
    }

    let mut cli: Option<VerifiedBinary> = None;
    let mut daemon: Option<VerifiedBinary> = None;
    let mut clipboard: Option<VerifiedBinary> = None;
    let mut gui: Option<VerifiedBinary> = None;

    for p in paths {
        let verified = inspect_omniput_pe_file(p)?;
        match verified.kind {
            BinaryKind::Cli => {
                if cli.is_some() {
                    return Err("duplicate omniput.exe (CLI) binary supplied".to_string());
                }
                cli = Some(verified);
            }
            BinaryKind::Daemon => {
                if daemon.is_some() {
                    return Err("duplicate omniput-daemon.exe (daemon) binary supplied".to_string());
                }
                daemon = Some(verified);
            }
            BinaryKind::Clipboard => {
                if no_clipboard {
                    return Err(format!(
                        "`{}` is {}, which cannot be included when --no-clipboard is set",
                        p.display(),
                        BinaryKind::Clipboard.label()
                    ));
                }
                if clipboard.is_some() {
                    return Err(
                        "duplicate omniput-clipboard.exe (clipboard) binary supplied".to_string(),
                    );
                }
                clipboard = Some(verified);
            }
            BinaryKind::Gui => {
                if !include_gui {
                    return Err(format!(
                        "`{}` is {}, which requires `--gui`",
                        p.display(),
                        BinaryKind::Gui.label()
                    ));
                }
                if gui.is_some() {
                    return Err("duplicate omniput-gui.exe (GUI) binary supplied".to_string());
                }
                gui = Some(verified);
            }
        }
    }

    Ok(UpdateBundle {
        cli: cli.ok_or_else(|| "missing omniput.exe (CLI) binary".to_string())?,
        daemon: daemon.ok_or_else(|| "missing omniput-daemon.exe (daemon) binary".to_string())?,
        clipboard,
        gui,
    })
}

pub(crate) trait ServiceTaskControl {
    fn stop_tasks(&self, include_clipboard: bool, include_gui: bool) -> Result<(), String>;
    fn start_tasks(&self, include_clipboard: bool, include_gui: bool) -> Result<(), String>;
}

pub(crate) struct SchtasksControl<'a> {
    pub(crate) runner: &'a dyn CommandRunner,
}

impl SchtasksControl<'_> {
    fn stop_one(&self, task_name: &str) -> Result<(), String> {
        let q = self
            .runner
            .run(
                "schtasks.exe",
                &["/Query".into(), "/TN".into(), task_name.into()],
            )
            .map_err(|e| format!("failed to run schtasks.exe: {e}"))?;
        if !q.success() {
            return Err(format!(
                "Task Scheduler task `{task_name}` is not registered ({}); install first with `omniput service install`",
                q.combined_detail()
            ));
        }
        // `/End` returns non-zero if the task is already Ready (not running),
        // which is fine because we also wait for the executable process to exit.
        let _ = self.runner.run(
            "schtasks.exe",
            &["/End".into(), "/TN".into(), task_name.into()],
        );
        Ok(())
    }

    fn start_one(&self, task_name: &str) -> Result<(), String> {
        let out = self
            .runner
            .run(
                "schtasks.exe",
                &["/Run".into(), "/TN".into(), task_name.into()],
            )
            .map_err(|e| format!("failed to run schtasks.exe: {e}"))?;
        if !out.success() {
            return Err(format!(
                "schtasks /Run ({task_name}) failed: {}",
                out.combined_detail()
            ));
        }
        Ok(())
    }
}

impl ServiceTaskControl for SchtasksControl<'_> {
    fn stop_tasks(&self, include_clipboard: bool, include_gui: bool) -> Result<(), String> {
        if include_gui {
            self.stop_one(WINDOWS_GUI_TASK_NAME)?;
        }
        if include_clipboard {
            self.stop_one(WINDOWS_CLIPBOARD_TASK_NAME)?;
        }
        self.stop_one(WINDOWS_TASK_NAME)
    }

    fn start_tasks(&self, include_clipboard: bool, include_gui: bool) -> Result<(), String> {
        self.start_one(WINDOWS_TASK_NAME)?;
        if include_clipboard {
            self.start_one(WINDOWS_CLIPBOARD_TASK_NAME)?;
        }
        if include_gui {
            self.start_one(WINDOWS_GUI_TASK_NAME)?;
        }
        Ok(())
    }
}

struct SwapTarget {
    src: PathBuf,
    live: PathBuf,
    old: PathBuf,
    new: PathBuf,
    wait_exit: bool,
    is_cli: bool,
}

impl SwapTarget {
    fn new(
        install_dir: &Path,
        filename: &str,
        src: PathBuf,
        wait_exit: bool,
        is_cli: bool,
    ) -> Self {
        Self {
            src,
            live: install_dir.join(filename),
            old: install_dir.join(format!("{filename}.old")),
            new: install_dir.join(format!("{filename}.new")),
            wait_exit,
            is_cli,
        }
    }
}

fn stage_new_binary(src: &Path, dst_new: &Path) -> Result<(), String> {
    let mut in_file =
        File::open(src).map_err(|e| format!("failed to open `{}`: {e}", src.display()))?;
    let mut out_file = File::create(dst_new)
        .map_err(|e| format!("failed to create staged file `{}`: {e}", dst_new.display()))?;
    std::io::copy(&mut in_file, &mut out_file)
        .map_err(|e| format!("failed to stage `{}`: {e}", dst_new.display()))?;
    out_file
        .sync_all()
        .map_err(|e| format!("failed to flush staged file `{}`: {e}", dst_new.display()))?;
    Ok(())
}

fn rollback_targets(targets: &[SwapTarget]) -> Result<(), String> {
    let mut errs = Vec::new();
    for t in targets {
        if t.old.exists() {
            let failed = t.live.with_extension("exe.failed");
            if failed.exists() {
                let _ = fs::remove_file(&failed);
            }
            if t.live.exists()
                && let Err(e) = fs::rename(&t.live, &failed)
            {
                errs.push(format!(
                    "rename `{}` -> `{}`: {e}",
                    t.live.display(),
                    failed.display()
                ));
                continue;
            }
            if let Err(e) = fs::rename(&t.old, &t.live) {
                errs.push(format!(
                    "restore `{}` -> `{}`: {e}",
                    t.old.display(),
                    t.live.display()
                ));
            }
            if failed.exists() {
                let _ = fs::remove_file(&failed);
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

fn wait_for_health_check(
    probe: &dyn IpcProbe,
    endpoint: &IpcEndpoint,
    require_clipboard: bool,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<IpcStatusReport, String> {
    let deadline = Instant::now() + timeout;
    let mut last_err;
    loop {
        match probe.check_status(endpoint) {
            Ok(report) => {
                if !require_clipboard || report.find_module("clipboard").is_some() {
                    return Ok(report);
                }
                last_err =
                    "omniput-daemon answered on IPC, but clipboard module did not register with core"
                        .to_string();
            }
            Err(err) => last_err = err,
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(last_err);
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(now));
        std::thread::sleep(sleep_for);
    }
}

pub(crate) struct WindowsUpdateEnv<'a> {
    pub(crate) install_dir: &'a Path,
    pub(crate) task_ctrl: &'a dyn ServiceTaskControl,
    pub(crate) waiter: &'a dyn ProcessWaiter,
    pub(crate) ipc_probe: &'a dyn IpcProbe,
    pub(crate) endpoint: &'a IpcEndpoint,
    pub(crate) exit_timeout: Duration,
    pub(crate) ipc_timeout: Duration,
    pub(crate) ipc_poll: Duration,
}

pub(crate) fn perform_windows_update(
    bundle: &UpdateBundle,
    ctx: &WindowsUpdateEnv<'_>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let install_dir = ctx.install_dir;
    let task_ctrl = ctx.task_ctrl;
    let waiter = ctx.waiter;
    let ipc_probe = ctx.ipc_probe;
    let endpoint = ctx.endpoint;
    let exit_timeout = ctx.exit_timeout;
    let ipc_timeout = ctx.ipc_timeout;
    let ipc_poll = ctx.ipc_poll;

    let has_clipboard = bundle.clipboard.is_some();
    let has_gui = bundle.gui.is_some();
    let mut targets = vec![SwapTarget::new(
        install_dir,
        "omniput-daemon.exe",
        bundle.daemon.path.clone(),
        true,
        false,
    )];
    if let Some(clip) = &bundle.clipboard {
        targets.push(SwapTarget::new(
            install_dir,
            "omniput-clipboard.exe",
            clip.path.clone(),
            true,
            false,
        ));
    }
    if let Some(gui) = &bundle.gui {
        targets.push(SwapTarget::new(
            install_dir,
            "omniput-gui.exe",
            gui.path.clone(),
            true,
            false,
        ));
    }
    targets.push(SwapTarget::new(
        install_dir,
        "omniput.exe",
        bundle.cli.path.clone(),
        false,
        true,
    ));

    for t in &targets {
        if !t.live.is_file() {
            return Err(format!(
                "`{}` is not installed in `{}`; run `omniput service install` first{}",
                t.live.display(),
                install_dir.display(),
                if t.wait_exit && t.live.ends_with("omniput-clipboard.exe") {
                    " (or pass --no-clipboard if installed without clipboard)"
                } else if t.wait_exit && t.live.ends_with("omniput-gui.exe") {
                    " (with --gui)"
                } else {
                    ""
                }
            ));
        }
    }

    // Clean up any leftover `.old` / `.new` files from prior updates before touching live files.
    for t in &targets {
        for stale in [&t.old, &t.new] {
            if stale.exists() {
                fs::remove_file(stale).map_err(|e| {
                    format!(
                        "cannot remove leftover `{}` before update: {e}",
                        stale.display()
                    )
                })?;
            }
        }
    }

    // Stage new files next to the targets on the same filesystem before stopping.
    for t in &targets {
        if let Err(err) = stage_new_binary(&t.src, &t.new) {
            for cleanup in &targets {
                let _ = fs::remove_file(&cleanup.new);
            }
            return Err(err);
        }
    }

    // Stop tasks and wait for running daemon/clipboard/GUI executables to exit.
    if let Err(err) = task_ctrl.stop_tasks(has_clipboard, has_gui) {
        for cleanup in &targets {
            let _ = fs::remove_file(&cleanup.new);
        }
        return Err(err);
    }
    for t in targets.iter().filter(|t| t.wait_exit) {
        match waiter.wait_for_exit(&t.live, exit_timeout) {
            Ok(true) => {}
            Ok(false) => {
                for cleanup in &targets {
                    let _ = fs::remove_file(&cleanup.new);
                }
                return Err(format!(
                    "timed out waiting for `{}` to exit after stopping task",
                    t.live.display()
                ));
            }
            Err(err) => {
                for cleanup in &targets {
                    let _ = fs::remove_file(&cleanup.new);
                }
                return Err(format!(
                    "failed waiting for `{}` exit: {err}",
                    t.live.display()
                ));
            }
        }
    }

    // Atomically swap each file: live -> .old, .new -> live.
    let swap_res: Result<(), String> = (|| {
        for t in &targets {
            fs::rename(&t.live, &t.old).map_err(|e| {
                format!(
                    "failed to back up `{}` to `{}`: {e}",
                    t.live.display(),
                    t.old.display()
                )
            })?;
            fs::rename(&t.new, &t.live)
                .map_err(|e| format!("failed to activate `{}`: {e}", t.live.display()))?;
        }
        Ok(())
    })();

    if let Err(err) = swap_res {
        for cleanup in &targets {
            let _ = fs::remove_file(&cleanup.new);
        }
        let rb = rollback_targets(&targets);
        let _ = task_ctrl.start_tasks(has_clipboard, has_gui);
        return match rb {
            Ok(()) => Err(format!("{err} (previous binaries restored)")),
            Err(rb_err) => Err(format!("{err}; rollback also failed: {rb_err}")),
        };
    }

    if let Err(start_err) = task_ctrl.start_tasks(has_clipboard, has_gui) {
        let _ = task_ctrl.stop_tasks(has_clipboard, has_gui);
        for t in targets.iter().filter(|t| t.wait_exit) {
            let _ = waiter.wait_for_exit(&t.live, exit_timeout);
        }
        let rb = rollback_targets(&targets);
        let _ = task_ctrl.start_tasks(has_clipboard, has_gui);
        return match rb {
            Ok(()) => Err(format!(
                "failed to start updated service ({start_err}); restored previous binaries"
            )),
            Err(rb_err) => Err(format!(
                "failed to start updated service ({start_err}); rollback also failed: {rb_err}"
            )),
        };
    }

    match wait_for_health_check(ipc_probe, endpoint, has_clipboard, ipc_timeout, ipc_poll) {
        Ok(report) => {
            for t in &targets {
                if let Err(err) = fs::remove_file(&t.old) {
                    if t.is_cli {
                        #[cfg(target_os = "windows")]
                        let scheduled = crate::sys::schedule_delete_on_reboot(&t.old).is_ok();
                        #[cfg(not(target_os = "windows"))]
                        let scheduled = false;
                        if scheduled {
                            let _ = writeln!(
                                out,
                                "Note: `{}` is in use by this CLI process and was scheduled for deletion on reboot.",
                                t.old.display()
                            );
                        } else {
                            let _ = writeln!(
                                out,
                                "Note: `{}` could not be removed immediately ({err}); it will be cleaned up on the next update.",
                                t.old.display()
                            );
                        }
                    } else {
                        let _ =
                            writeln!(out, "Note: could not remove `{}` ({err}).", t.old.display());
                    }
                }
            }
            let mut parts = vec![
                format!("CLI {}", bundle.cli.version),
                format!("daemon {}", bundle.daemon.version),
            ];
            if let Some(clip) = &bundle.clipboard {
                parts.push(format!("clipboard {}", clip.version));
            }
            if let Some(gui) = &bundle.gui {
                parts.push(format!("gui {}", gui.version));
            }
            let _ = writeln!(
                out,
                "Updated omniput ({}) in `{}`.",
                parts.join(", "),
                install_dir.display()
            );
            let _ = writeln!(out, "Daemon IPC ({endpoint}): {}", report.summary);
            if let Some(m) = report.find_module("clipboard") {
                let _ = writeln!(
                    out,
                    "Clipboard module: registered (v{})",
                    m.protocol_version
                );
            }
            Ok(())
        }
        Err(health_err) => {
            let _ = task_ctrl.stop_tasks(has_clipboard, has_gui);
            for t in targets.iter().filter(|t| t.wait_exit) {
                let _ = waiter.wait_for_exit(&t.live, exit_timeout);
            }
            let rb = rollback_targets(&targets);
            let restart_res = task_ctrl.start_tasks(has_clipboard, has_gui);
            match (rb, restart_res) {
                (Ok(()), Ok(())) => Err(format!(
                    "updated install failed health check within {}s ({health_err}); restored previous binaries and restarted tasks",
                    ipc_timeout.as_secs()
                )),
                (Ok(()), Err(re)) => Err(format!(
                    "updated install failed health check ({health_err}); restored previous binaries, but failed to restart tasks: {re}"
                )),
                (Err(rb_err), _) => Err(format!(
                    "updated install failed health check ({health_err}); rollback failed: {rb_err}"
                )),
            }
        }
    }
}

pub(crate) fn run_update_linux(files: &[PathBuf], out: &mut dyn Write) -> Result<(), String> {
    if !files.is_empty() {
        let _ = writeln!(
            out,
            "Note: file arguments are ignored on Linux (`omniput update` does not replace files on Linux)."
        );
    }
    let _ = writeln!(
        out,
        "On Linux, update omniput via your package manager or rebuild/reinstall from source."
    );
    let _ = writeln!(
        out,
        "After updating the binaries, restart the daemon service with:"
    );
    let _ = writeln!(out, "  omniput service restart");
    let _ = writeln!(out, "  (or: systemctl --user restart omniput.service)");
    Ok(())
}

pub(crate) fn run_update_command(
    files: Vec<PathBuf>,
    no_clipboard: bool,
    include_gui: bool,
    endpoint: &IpcEndpoint,
    out: &mut dyn Write,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let bundle = resolve_update_bundle(&files, no_clipboard, include_gui)?;
        let env = ProcessEnv;
        let install_dir = windows_install_dir(InstallScope::System, &env)?;
        let runner = SystemCommandRunner;
        let task_ctrl = SchtasksControl { runner: &runner };
        let waiter = PlatformProcessWaiter;
        let probe = RealIpcProbe;
        perform_windows_update(
            &bundle,
            &WindowsUpdateEnv {
                install_dir: &install_dir,
                task_ctrl: &task_ctrl,
                waiter: &waiter,
                ipc_probe: &probe,
                endpoint,
                exit_timeout: UPDATE_EXIT_WAIT_TIMEOUT,
                ipc_timeout: UPDATE_IPC_WAIT_TIMEOUT,
                ipc_poll: UPDATE_IPC_POLL_INTERVAL,
            },
            out,
        )
    }

    #[cfg(target_os = "linux")]
    {
        let _ = (no_clipboard, include_gui, endpoint);
        run_update_linux(&files, out)
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (
            files,
            no_clipboard,
            include_gui,
            endpoint,
            out,
            ProcessEnv,
            SystemCommandRunner,
            PlatformProcessWaiter,
            RealIpcProbe,
            windows_install_dir
                as fn(InstallScope, &dyn crate::service::EnvLookup) -> Result<PathBuf, String>,
            UPDATE_EXIT_WAIT_TIMEOUT,
            UPDATE_IPC_WAIT_TIMEOUT,
            UPDATE_IPC_POLL_INTERVAL,
        );
        Err("update is only supported on Windows and Linux".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{CommandOutput, RegisteredModuleSummary};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    fn build_test_marker(kind: u8, version: &[u8]) -> [u8; 64] {
        let mut buf = [0u8; 64];
        let mut magic = [0u8; 16];
        for (i, b) in MARKER_MAGIC_XORED.iter().enumerate() {
            magic[i] = b ^ MARKER_XOR_KEY;
        }
        buf[..16].copy_from_slice(&magic);
        buf[16] = kind;
        let ver_len = version.len().min(42);
        buf[17] = ver_len as u8;
        buf[18..18 + ver_len].copy_from_slice(&version[..ver_len]);
        let hash = fnv1a_32(&buf[..60]);
        buf[60..64].copy_from_slice(&hash.to_be_bytes());
        buf
    }

    fn build_synthetic_pe(subsystem: u16, is_dll: bool, payload: &[u8]) -> Vec<u8> {
        let e_lfanew: usize = 0x80;
        let opt_off = e_lfanew + 24;
        let size_of_opt: u16 = 112;
        let header_end = opt_off + size_of_opt as usize;
        let mut buf = vec![0u8; header_end + payload.len() + 64];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3c..0x40].copy_from_slice(&(e_lfanew as u32).to_le_bytes());
        buf[e_lfanew..e_lfanew + 4].copy_from_slice(b"PE\0\0");

        let coff_off = e_lfanew + 4;
        buf[coff_off + 16..coff_off + 18].copy_from_slice(&size_of_opt.to_le_bytes());
        let mut chars = IMAGE_FILE_EXECUTABLE_IMAGE;
        if is_dll {
            chars |= IMAGE_FILE_DLL;
        }
        buf[coff_off + 18..coff_off + 20].copy_from_slice(&chars.to_le_bytes());
        buf[opt_off..opt_off + 2].copy_from_slice(&PE32_PLUS_MAGIC.to_le_bytes());
        buf[opt_off + 68..opt_off + 70].copy_from_slice(&subsystem.to_le_bytes());
        buf[header_end..header_end + payload.len()].copy_from_slice(payload);
        buf
    }

    fn temp_dir_for(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "omniput-upd-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn pe_marker_validation_accepts_expected_and_rejects_invalid_binaries() {
        let cli_pe = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_CUI,
            false,
            &build_test_marker(b'C', b"0.2.0"),
        );
        let daemon_pe = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'D', b"0.2.0"),
        );
        let clip_pe = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'L', b"0.2.0"),
        );

        let v_cli = inspect_omniput_pe_bytes(Path::new("omniput.exe"), &cli_pe).unwrap();
        assert_eq!(v_cli.kind, BinaryKind::Cli);
        assert_eq!(v_cli.version, "0.2.0");

        let v_daemon =
            inspect_omniput_pe_bytes(Path::new("omniput-daemon.exe"), &daemon_pe).unwrap();
        assert_eq!(v_daemon.kind, BinaryKind::Daemon);
        assert_eq!(v_daemon.version, "0.2.0");

        let v_clip =
            inspect_omniput_pe_bytes(Path::new("omniput-clipboard.exe"), &clip_pe).unwrap();
        assert_eq!(v_clip.kind, BinaryKind::Clipboard);
        assert_eq!(v_clip.version, "0.2.0");

        // Rejects non-PE even if marker bytes appear inside
        let mut not_pe = b"#!/bin/sh\n".to_vec();
        not_pe.extend_from_slice(&build_test_marker(b'C', b"0.2.0"));
        assert!(inspect_omniput_pe_bytes(Path::new("fake.exe"), &not_pe).is_err());

        // Rejects PE without marker (e.g. notepad.exe)
        let foreign_pe = build_synthetic_pe(IMAGE_SUBSYSTEM_WINDOWS_GUI, false, b"notepad");
        assert!(inspect_omniput_pe_bytes(Path::new("notepad.exe"), &foreign_pe).is_err());

        // Rejects DLL
        let dll_pe = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            true,
            &build_test_marker(b'D', b"0.2.0"),
        );
        assert!(inspect_omniput_pe_bytes(Path::new("plugin.dll"), &dll_pe).is_err());

        // Rejects wrong subsystem (e.g. clipboard marker in CUI binary)
        let wrong_sub = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_CUI,
            false,
            &build_test_marker(b'L', b"0.2.0"),
        );
        assert!(inspect_omniput_pe_bytes(Path::new("bad.exe"), &wrong_sub).is_err());
    }

    #[test]
    fn resolve_update_bundle_supports_dir_and_explicit_files_and_rejects_wrong_kind_or_missing() {
        let dir = temp_dir_for("bundle");
        let cli_path = dir.join("omniput.exe");
        let daemon_path = dir.join("omniput-daemon.exe");
        let clip_path = dir.join("omniput-clipboard.exe");

        let cli_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_CUI,
            false,
            &build_test_marker(b'C', b"0.2.0"),
        );
        let daemon_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'D', b"0.2.0"),
        );
        let clip_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'L', b"0.2.0"),
        );

        fs::write(&cli_path, &cli_bytes).unwrap();
        fs::write(&daemon_path, &daemon_bytes).unwrap();
        // Missing omniput-clipboard.exe in dir is rejected unless --no-clipboard
        let err_missing =
            resolve_update_bundle(std::slice::from_ref(&dir), false, false).unwrap_err();
        assert!(err_missing.contains("omniput-clipboard.exe"));

        // With --no-clipboard, 2 binaries in dir or explicit args succeed
        let b_noclip_dir = resolve_update_bundle(std::slice::from_ref(&dir), true, false).unwrap();
        assert!(b_noclip_dir.clipboard.is_none());
        let b_noclip_files =
            resolve_update_bundle(&[daemon_path.clone(), cli_path.clone()], true, false).unwrap();
        assert!(b_noclip_files.clipboard.is_none());

        // Write omniput-clipboard.exe -> directory and 3-file modes both work in any order
        fs::write(&clip_path, &clip_bytes).unwrap();
        let b_dir = resolve_update_bundle(std::slice::from_ref(&dir), false, false).unwrap();
        assert_eq!(b_dir.cli.path, cli_path);
        assert_eq!(b_dir.daemon.path, daemon_path);
        assert_eq!(b_dir.clipboard.as_ref().unwrap().path, clip_path);
        assert!(b_dir.gui.is_none());

        let b_reordered = resolve_update_bundle(
            &[clip_path.clone(), daemon_path.clone(), cli_path.clone()],
            false,
            false,
        )
        .unwrap();
        assert_eq!(b_reordered, b_dir);

        // With --gui, omniput-gui.exe is required and verified
        let gui_path = dir.join("omniput-gui.exe");
        let gui_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'G', b"0.2.0"),
        );
        assert!(resolve_update_bundle(std::slice::from_ref(&dir), false, true).is_err());
        fs::write(&gui_path, &gui_bytes).unwrap();
        let b_gui = resolve_update_bundle(std::slice::from_ref(&dir), false, true).unwrap();
        assert_eq!(b_gui.gui.as_ref().unwrap().path, gui_path);

        // Rejects wrong binary kind in dir (e.g. daemon bytes placed at omniput-clipboard.exe)
        fs::write(&clip_path, &daemon_bytes).unwrap();
        let err_wrong_kind =
            resolve_update_bundle(std::slice::from_ref(&dir), false, false).unwrap_err();
        assert!(err_wrong_kind.contains("expected omniput-clipboard.exe"));

        // Rejects duplicate explicit kinds or missing count
        assert!(
            resolve_update_bundle(
                &[cli_path.clone(), cli_path.clone(), daemon_path.clone()],
                false,
                false
            )
            .is_err()
        );
        assert!(resolve_update_bundle(&[cli_path.clone(), daemon_path], false, false).is_err());
        assert!(
            resolve_update_bundle(std::slice::from_ref(&dir.join("missing")), false, false)
                .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    struct RecordingRunner {
        calls: Mutex<Vec<Vec<String>>>,
    }
    impl RecordingRunner {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl CommandRunner for RecordingRunner {
        fn run(&self, _program: &str, args: &[String]) -> std::io::Result<CommandOutput> {
            self.calls.lock().unwrap().push(args.to_vec());
            Ok(CommandOutput {
                status_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    struct OkWaiter;
    impl ProcessWaiter for OkWaiter {
        fn wait_for_exit(&self, _exe_path: &Path, _timeout: Duration) -> std::io::Result<bool> {
            Ok(true)
        }
    }

    struct ScriptedProbe {
        attempts: AtomicUsize,
        daemon_ready_on: usize,
        clipboard_ready_on: usize,
    }
    impl IpcProbe for ScriptedProbe {
        fn check_status(&self, _endpoint: &IpcEndpoint) -> Result<IpcStatusReport, String> {
            let n = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
            if n < self.daemon_ready_on {
                return Err("starting".to_string());
            }
            let local_modules = if n >= self.clipboard_ready_on {
                vec![RegisteredModuleSummary {
                    name: "clipboard".to_string(),
                    protocol_version: 1,
                    config_error_count: 0,
                }]
            } else {
                Vec::new()
            };
            Ok(IpcStatusReport {
                summary: "answering (device=desktop)".to_string(),
                local_modules,
            })
        }
    }

    fn write_three_new_binaries(stage_dir: &Path) -> UpdateBundle {
        let new_cli_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_CUI,
            false,
            &build_test_marker(b'C', b"0.2.0"),
        );
        let new_daemon_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'D', b"0.2.0"),
        );
        let new_clip_bytes = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_GUI,
            false,
            &build_test_marker(b'L', b"0.2.0"),
        );
        fs::write(stage_dir.join("omniput.exe"), &new_cli_bytes).unwrap();
        fs::write(stage_dir.join("omniput-daemon.exe"), &new_daemon_bytes).unwrap();
        fs::write(stage_dir.join("omniput-clipboard.exe"), &new_clip_bytes).unwrap();
        resolve_update_bundle(std::slice::from_ref(&stage_dir.to_path_buf()), false, false).unwrap()
    }

    #[test]
    fn windows_update_swaps_all_three_and_cleans_old_after_daemon_and_clipboard_ready() {
        let root = temp_dir_for("upd-ok");
        let install_dir = root.join("install");
        let stage_dir = root.join("new");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        fs::write(install_dir.join("omniput.exe"), b"old-cli").unwrap();
        fs::write(install_dir.join("omniput-daemon.exe"), b"old-daemon").unwrap();
        fs::write(install_dir.join("omniput-clipboard.exe"), b"old-clip").unwrap();

        let bundle = write_three_new_binaries(&stage_dir);
        let runner = RecordingRunner::new();
        let ctrl = SchtasksControl { runner: &runner };
        let probe = ScriptedProbe {
            attempts: AtomicUsize::new(0),
            daemon_ready_on: 1,
            clipboard_ready_on: 2,
        };
        let mut out = Vec::new();
        perform_windows_update(
            &bundle,
            &WindowsUpdateEnv {
                install_dir: &install_dir,
                task_ctrl: &ctrl,
                waiter: &OkWaiter,
                ipc_probe: &probe,
                endpoint: &IpcEndpoint::from_path(r"\\.\pipe\omniput-ipc-test"),
                exit_timeout: Duration::from_secs(1),
                ipc_timeout: Duration::from_millis(200),
                ipc_poll: Duration::from_millis(5),
            },
            &mut out,
        )
        .unwrap();

        assert_eq!(
            fs::read(install_dir.join("omniput.exe")).unwrap(),
            fs::read(&bundle.cli.path).unwrap()
        );
        assert_eq!(
            fs::read(install_dir.join("omniput-daemon.exe")).unwrap(),
            fs::read(&bundle.daemon.path).unwrap()
        );
        assert_eq!(
            fs::read(install_dir.join("omniput-clipboard.exe")).unwrap(),
            fs::read(&bundle.clipboard.as_ref().unwrap().path).unwrap()
        );
        assert!(!install_dir.join("omniput.exe.old").exists());
        assert!(!install_dir.join("omniput-daemon.exe.old").exists());
        assert!(!install_dir.join("omniput-clipboard.exe.old").exists());

        let calls = runner.calls();
        assert_eq!(
            calls,
            vec![
                vec![
                    "/Query".to_string(),
                    "/TN".to_string(),
                    "Omniput Clipboard".to_string()
                ],
                vec![
                    "/End".to_string(),
                    "/TN".to_string(),
                    "Omniput Clipboard".to_string()
                ],
                vec![
                    "/Query".to_string(),
                    "/TN".to_string(),
                    "Omniput".to_string()
                ],
                vec!["/End".to_string(), "/TN".to_string(), "Omniput".to_string()],
                vec!["/Run".to_string(), "/TN".to_string(), "Omniput".to_string()],
                vec![
                    "/Run".to_string(),
                    "/TN".to_string(),
                    "Omniput Clipboard".to_string()
                ],
            ]
        );

        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("Updated omniput (CLI 0.2.0, daemon 0.2.0, clipboard 0.2.0)"));
        assert!(out_str.contains("Clipboard module: registered (v1)"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_update_rolls_back_all_three_when_ipc_or_clipboard_module_fails_health_check() {
        for (tag, daemon_ready_on) in [("ipc-timeout", usize::MAX), ("clip-absent", 1)] {
            let root = temp_dir_for(tag);
            let install_dir = root.join("install");
            let stage_dir = root.join("new");
            fs::create_dir_all(&install_dir).unwrap();
            fs::create_dir_all(&stage_dir).unwrap();

            let old_cli = b"old-cli-bytes";
            let old_daemon = b"old-daemon-bytes";
            let old_clip = b"old-clip-bytes";
            fs::write(install_dir.join("omniput.exe"), old_cli).unwrap();
            fs::write(install_dir.join("omniput-daemon.exe"), old_daemon).unwrap();
            fs::write(install_dir.join("omniput-clipboard.exe"), old_clip).unwrap();

            let bundle = write_three_new_binaries(&stage_dir);
            let runner = RecordingRunner::new();
            let ctrl = SchtasksControl { runner: &runner };
            let probe = ScriptedProbe {
                attempts: AtomicUsize::new(0),
                daemon_ready_on,
                clipboard_ready_on: usize::MAX,
            };
            let err = perform_windows_update(
                &bundle,
                &WindowsUpdateEnv {
                    install_dir: &install_dir,
                    task_ctrl: &ctrl,
                    waiter: &OkWaiter,
                    ipc_probe: &probe,
                    endpoint: &IpcEndpoint::from_path(r"\\.\pipe\omniput-ipc-test"),
                    exit_timeout: Duration::from_secs(1),
                    ipc_timeout: Duration::from_millis(20),
                    ipc_poll: Duration::from_millis(5),
                },
                &mut Vec::new(),
            )
            .unwrap_err();

            assert!(err.contains("restored previous binaries"));
            if daemon_ready_on == 1 {
                assert!(err.contains("clipboard module did not register"));
            }
            assert_eq!(fs::read(install_dir.join("omniput.exe")).unwrap(), old_cli);
            assert_eq!(
                fs::read(install_dir.join("omniput-daemon.exe")).unwrap(),
                old_daemon
            );
            assert_eq!(
                fs::read(install_dir.join("omniput-clipboard.exe")).unwrap(),
                old_clip
            );
            assert!(!install_dir.join("omniput.exe.old").exists());
            assert!(!install_dir.join("omniput-daemon.exe.old").exists());
            assert!(!install_dir.join("omniput-clipboard.exe.old").exists());

            // Verify stop->start->stop->start sequence across both tasks
            let calls = runner.calls();
            let run_tasks: Vec<&str> = calls
                .iter()
                .filter(|c| c.first().map(String::as_str) == Some("/Run"))
                .map(|c| c[2].as_str())
                .collect();
            assert_eq!(
                run_tasks,
                vec![
                    "Omniput",
                    "Omniput Clipboard",
                    "Omniput",
                    "Omniput Clipboard"
                ]
            );

            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn linux_update_prints_package_manager_and_restart_guidance() {
        let mut out = Vec::new();
        run_update_linux(&[], &mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("package manager"));
        assert!(s.contains("omniput service restart"));
        assert!(s.contains("systemctl --user restart omniput.service"));
    }
}
