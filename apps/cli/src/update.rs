#![allow(dead_code)]

//! Self-update command (`omniput update <files...>`).
//!
//! - **Windows:** validates that the supplied files are genuine `omniput.exe`
//!   and `omniput-daemon.exe` PE executables carrying matching build-time
//!   embedded markers, elevates via UAC, stops the scheduled task, waits for
//!   `omniput-daemon.exe` to exit, replaces both files atomically per file via
//!   same-directory staging and rename while keeping `.old` backups, starts the
//!   task, and removes `.old` once the new daemon answers on IPC (or restores
//!   `.old` and restarts the previous daemon on timeout).
//! - **Linux:** prints package-manager / local-build guidance and service
//!   restart commands without modifying any files.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use omniput_ipc::IpcEndpoint;

use crate::service::{CommandRunner, IpcProbe, ProcessWaiter, WINDOWS_TASK_NAME};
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
}

impl BinaryKind {
    const fn marker_byte(self) -> u8 {
        match self {
            Self::Cli => b'C',
            Self::Daemon => b'D',
        }
    }

    const fn expected_pe_subsystem(self) -> u16 {
        match self {
            Self::Cli => IMAGE_SUBSYSTEM_WINDOWS_CUI,
            Self::Daemon => IMAGE_SUBSYSTEM_WINDOWS_GUI,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Cli => "omniput.exe (CLI)",
            Self::Daemon => "omniput-daemon.exe (daemon)",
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
pub(crate) struct UpdatePair {
    pub(crate) cli: VerifiedBinary,
    pub(crate) daemon: VerifiedBinary,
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

/// Validates that `bytes` represent an omniput Windows PE binary (`omniput.exe`
/// or `omniput-daemon.exe`), verifying PE headers, subsystem, and the
/// build-time embedded binary marker + checksum.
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

pub(crate) fn resolve_update_pair(files: &[PathBuf]) -> Result<UpdatePair, String> {
    if files.len() != 2 {
        return Err(format!(
            "expected exactly 2 files (<omniput.exe> and <omniput-daemon.exe>), got {}",
            files.len()
        ));
    }
    let a = inspect_omniput_pe_file(&files[0])?;
    let b = inspect_omniput_pe_file(&files[1])?;
    match (a.kind, b.kind) {
        (BinaryKind::Cli, BinaryKind::Daemon) => Ok(UpdatePair { cli: a, daemon: b }),
        (BinaryKind::Daemon, BinaryKind::Cli) => Ok(UpdatePair { cli: b, daemon: a }),
        (same, _) => Err(format!(
            "both files are {}; supply one omniput.exe and one omniput-daemon.exe",
            same.label()
        )),
    }
}

pub(crate) trait ServiceTaskControl {
    fn stop_task(&self) -> Result<(), String>;
    fn start_task(&self) -> Result<(), String>;
}

pub(crate) struct SchtasksControl<'a> {
    pub(crate) runner: &'a dyn CommandRunner,
}

impl ServiceTaskControl for SchtasksControl<'_> {
    fn stop_task(&self) -> Result<(), String> {
        let q = self
            .runner
            .run(
                "schtasks.exe",
                &["/Query".into(), "/TN".into(), WINDOWS_TASK_NAME.into()],
            )
            .map_err(|e| format!("failed to run schtasks.exe: {e}"))?;
        if !q.success() {
            return Err(format!(
                "Task Scheduler task `{WINDOWS_TASK_NAME}` is not registered ({}); install first with `omniput service install`",
                q.combined_detail()
            ));
        }
        // `/End` returns non-zero if the task is already Ready (not running),
        // which is fine because we also wait for the daemon process to exit.
        let _ = self.runner.run(
            "schtasks.exe",
            &["/End".into(), "/TN".into(), WINDOWS_TASK_NAME.into()],
        );
        Ok(())
    }

    fn start_task(&self) -> Result<(), String> {
        let out = self
            .runner
            .run(
                "schtasks.exe",
                &["/Run".into(), "/TN".into(), WINDOWS_TASK_NAME.into()],
            )
            .map_err(|e| format!("failed to run schtasks.exe: {e}"))?;
        if !out.success() {
            return Err(format!("schtasks /Run failed: {}", out.combined_detail()));
        }
        Ok(())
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

fn rollback_swap(
    daemon_live: &Path,
    daemon_old: &Path,
    cli_live: &Path,
    cli_old: &Path,
) -> Result<(), String> {
    let mut errs = Vec::new();
    for (live, old) in [(daemon_live, daemon_old), (cli_live, cli_old)] {
        if old.exists() {
            let failed = live.with_extension("exe.failed");
            if failed.exists() {
                let _ = fs::remove_file(&failed);
            }
            if live.exists()
                && let Err(e) = fs::rename(live, &failed)
            {
                errs.push(format!(
                    "rename `{}` -> `{}`: {e}",
                    live.display(),
                    failed.display()
                ));
                continue;
            }
            if let Err(e) = fs::rename(old, live) {
                errs.push(format!(
                    "restore `{}` -> `{}`: {e}",
                    old.display(),
                    live.display()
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

fn wait_for_ipc_ready(
    probe: &dyn IpcProbe,
    endpoint: &IpcEndpoint,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut last_err;
    loop {
        match probe.check_status(endpoint) {
            Ok(summary) => return Ok(summary),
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
    pair: &UpdatePair,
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
    let cli_live = install_dir.join("omniput.exe");
    let daemon_live = install_dir.join("omniput-daemon.exe");
    if !cli_live.is_file() || !daemon_live.is_file() {
        return Err(format!(
            "omniput is not installed in `{}`; run `omniput service install` first",
            install_dir.display()
        ));
    }

    let cli_old = install_dir.join("omniput.exe.old");
    let daemon_old = install_dir.join("omniput-daemon.exe.old");
    let cli_new = install_dir.join("omniput.exe.new");
    let daemon_new = install_dir.join("omniput-daemon.exe.new");

    // Clean up any leftover `.old` / `.new` files from prior updates before touching live files.
    for stale in [&cli_old, &daemon_old, &cli_new, &daemon_new] {
        if stale.exists() {
            fs::remove_file(stale).map_err(|e| {
                format!(
                    "cannot remove leftover `{}` before update: {e}",
                    stale.display()
                )
            })?;
        }
    }

    // Stage new files next to the targets on the same filesystem before stopping.
    if let Err(err) = stage_new_binary(&pair.daemon.path, &daemon_new)
        .and_then(|()| stage_new_binary(&pair.cli.path, &cli_new))
    {
        let _ = fs::remove_file(&daemon_new);
        let _ = fs::remove_file(&cli_new);
        return Err(err);
    }

    // Stop the task and wait until `omniput-daemon.exe` has exited.
    if let Err(err) = task_ctrl.stop_task() {
        let _ = fs::remove_file(&daemon_new);
        let _ = fs::remove_file(&cli_new);
        return Err(err);
    }
    match waiter.wait_for_exit(&daemon_live, exit_timeout) {
        Ok(true) => {}
        Ok(false) => {
            let _ = fs::remove_file(&daemon_new);
            let _ = fs::remove_file(&cli_new);
            return Err(format!(
                "timed out waiting for `{}` to exit after stopping task",
                daemon_live.display()
            ));
        }
        Err(err) => {
            let _ = fs::remove_file(&daemon_new);
            let _ = fs::remove_file(&cli_new);
            return Err(format!("failed waiting for daemon exit: {err}"));
        }
    }

    // Atomically swap each file: live -> .old, .new -> live.
    let swap_res: Result<(), String> = (|| {
        fs::rename(&daemon_live, &daemon_old).map_err(|e| {
            format!(
                "failed to back up `{}` to `{}`: {e}",
                daemon_live.display(),
                daemon_old.display()
            )
        })?;
        fs::rename(&daemon_new, &daemon_live)
            .map_err(|e| format!("failed to activate `{}`: {e}", daemon_live.display()))?;
        fs::rename(&cli_live, &cli_old).map_err(|e| {
            format!(
                "failed to back up `{}` to `{}`: {e}",
                cli_live.display(),
                cli_old.display()
            )
        })?;
        fs::rename(&cli_new, &cli_live)
            .map_err(|e| format!("failed to activate `{}`: {e}", cli_live.display()))?;
        Ok(())
    })();

    if let Err(err) = swap_res {
        let _ = fs::remove_file(&daemon_new);
        let _ = fs::remove_file(&cli_new);
        let rb = rollback_swap(&daemon_live, &daemon_old, &cli_live, &cli_old);
        let _ = task_ctrl.start_task();
        return match rb {
            Ok(()) => Err(format!("{err} (previous binaries restored)")),
            Err(rb_err) => Err(format!("{err}; rollback also failed: {rb_err}")),
        };
    }

    if let Err(start_err) = task_ctrl.start_task() {
        let rb = rollback_swap(&daemon_live, &daemon_old, &cli_live, &cli_old);
        let _ = task_ctrl.start_task();
        return match rb {
            Ok(()) => Err(format!(
                "failed to start updated daemon ({start_err}); restored previous binaries"
            )),
            Err(rb_err) => Err(format!(
                "failed to start updated daemon ({start_err}); rollback also failed: {rb_err}"
            )),
        };
    }

    match wait_for_ipc_ready(ipc_probe, endpoint, ipc_timeout, ipc_poll) {
        Ok(summary) => {
            if let Err(err) = fs::remove_file(&daemon_old) {
                let _ = writeln!(
                    out,
                    "Note: could not remove `{}` ({err}).",
                    daemon_old.display()
                );
            }
            if let Err(err) = fs::remove_file(&cli_old) {
                #[cfg(target_os = "windows")]
                let scheduled = crate::sys::schedule_delete_on_reboot(&cli_old).is_ok();
                #[cfg(not(target_os = "windows"))]
                let scheduled = false;
                if scheduled {
                    let _ = writeln!(
                        out,
                        "Note: `{}` is in use by this CLI process and was scheduled for deletion on reboot.",
                        cli_old.display()
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "Note: `{}` could not be removed immediately ({err}); it will be cleaned up on the next update.",
                        cli_old.display()
                    );
                }
            }
            let _ = writeln!(
                out,
                "Updated omniput (CLI {}, daemon {}) in `{}`.",
                pair.cli.version,
                pair.daemon.version,
                install_dir.display()
            );
            let _ = writeln!(out, "Daemon IPC ({endpoint}): {summary}");
            Ok(())
        }
        Err(ipc_err) => {
            let _ = task_ctrl.stop_task();
            let _ = waiter.wait_for_exit(&daemon_live, exit_timeout);
            let rb = rollback_swap(&daemon_live, &daemon_old, &cli_live, &cli_old);
            let restart_res = task_ctrl.start_task();
            match (rb, restart_res) {
                (Ok(()), Ok(())) => Err(format!(
                    "updated daemon did not answer on IPC within {}s ({ipc_err}); restored previous binaries and restarted task",
                    ipc_timeout.as_secs()
                )),
                (Ok(()), Err(re)) => Err(format!(
                    "updated daemon did not answer on IPC ({ipc_err}); restored previous binaries, but failed to restart task: {re}"
                )),
                (Err(rb_err), _) => Err(format!(
                    "updated daemon did not answer on IPC ({ipc_err}); rollback failed: {rb_err}"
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
    endpoint: &IpcEndpoint,
    out: &mut dyn Write,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let pair = resolve_update_pair(&files)?;
        let env = ProcessEnv;
        let install_dir = windows_install_dir(InstallScope::System, &env)?;
        let runner = SystemCommandRunner;
        let task_ctrl = SchtasksControl { runner: &runner };
        let waiter = PlatformProcessWaiter;
        let probe = RealIpcProbe;
        perform_windows_update(
            &pair,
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
        let _ = endpoint;
        run_update_linux(&files, out)
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (
            files,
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

        let v_cli = inspect_omniput_pe_bytes(Path::new("omniput.exe"), &cli_pe).unwrap();
        assert_eq!(v_cli.kind, BinaryKind::Cli);
        assert_eq!(v_cli.version, "0.2.0");

        let v_daemon =
            inspect_omniput_pe_bytes(Path::new("omniput-daemon.exe"), &daemon_pe).unwrap();
        assert_eq!(v_daemon.kind, BinaryKind::Daemon);
        assert_eq!(v_daemon.version, "0.2.0");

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

        // Rejects wrong subsystem (e.g. daemon marker in CUI binary)
        let wrong_sub = build_synthetic_pe(
            IMAGE_SUBSYSTEM_WINDOWS_CUI,
            false,
            &build_test_marker(b'D', b"0.2.0"),
        );
        assert!(inspect_omniput_pe_bytes(Path::new("bad.exe"), &wrong_sub).is_err());
    }

    #[test]
    fn resolve_update_pair_accepts_either_order_and_rejects_duplicates() {
        let dir = temp_dir_for("pair");
        let cli_path = dir.join("omniput.exe");
        let daemon_path = dir.join("omniput-daemon.exe");
        fs::write(
            &cli_path,
            build_synthetic_pe(
                IMAGE_SUBSYSTEM_WINDOWS_CUI,
                false,
                &build_test_marker(b'C', b"0.2.0"),
            ),
        )
        .unwrap();
        fs::write(
            &daemon_path,
            build_synthetic_pe(
                IMAGE_SUBSYSTEM_WINDOWS_GUI,
                false,
                &build_test_marker(b'D', b"0.2.0"),
            ),
        )
        .unwrap();

        let pair1 = resolve_update_pair(&[cli_path.clone(), daemon_path.clone()]).unwrap();
        assert_eq!(pair1.cli.path, cli_path);
        assert_eq!(pair1.daemon.path, daemon_path);

        let pair2 = resolve_update_pair(&[daemon_path.clone(), cli_path.clone()]).unwrap();
        assert_eq!(pair2.cli.path, cli_path);
        assert_eq!(pair2.daemon.path, daemon_path);

        assert!(resolve_update_pair(&[cli_path.clone(), cli_path.clone()]).is_err());
        assert!(resolve_update_pair(std::slice::from_ref(&cli_path)).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    struct MockTaskCtrl {
        events: Mutex<Vec<&'static str>>,
    }
    impl MockTaskCtrl {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }
    }
    impl ServiceTaskControl for MockTaskCtrl {
        fn stop_task(&self) -> Result<(), String> {
            self.events.lock().unwrap().push("stop");
            Ok(())
        }
        fn start_task(&self) -> Result<(), String> {
            self.events.lock().unwrap().push("start");
            Ok(())
        }
    }

    struct OkWaiter;
    impl ProcessWaiter for OkWaiter {
        fn wait_for_exit(&self, _exe_path: &Path, _timeout: Duration) -> std::io::Result<bool> {
            Ok(true)
        }
    }

    struct CountingProbe {
        succeed_on_attempt: usize,
        attempts: AtomicUsize,
    }
    impl IpcProbe for CountingProbe {
        fn check_status(&self, _endpoint: &IpcEndpoint) -> Result<String, String> {
            let n = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= self.succeed_on_attempt {
                Ok("answering (device=desktop)".to_string())
            } else {
                Err("starting".to_string())
            }
        }
    }

    #[test]
    fn windows_update_swaps_atomically_and_cleans_old_after_ipc_answers() {
        let root = temp_dir_for("upd-ok");
        let install_dir = root.join("install");
        let stage_dir = root.join("new");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let old_cli = b"old-cli-bytes";
        let old_daemon = b"old-daemon-bytes";
        fs::write(install_dir.join("omniput.exe"), old_cli).unwrap();
        fs::write(install_dir.join("omniput-daemon.exe"), old_daemon).unwrap();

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
        let new_cli_path = stage_dir.join("omniput.exe");
        let new_daemon_path = stage_dir.join("omniput-daemon.exe");
        fs::write(&new_cli_path, &new_cli_bytes).unwrap();
        fs::write(&new_daemon_path, &new_daemon_bytes).unwrap();

        let pair = resolve_update_pair(&[new_cli_path, new_daemon_path]).unwrap();
        let ctrl = MockTaskCtrl::new();
        let probe = CountingProbe {
            succeed_on_attempt: 2,
            attempts: AtomicUsize::new(0),
        };
        let mut out = Vec::new();
        perform_windows_update(
            &pair,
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
            new_cli_bytes
        );
        assert_eq!(
            fs::read(install_dir.join("omniput-daemon.exe")).unwrap(),
            new_daemon_bytes
        );
        assert!(!install_dir.join("omniput.exe.old").exists());
        assert!(!install_dir.join("omniput-daemon.exe.old").exists());
        assert_eq!(*ctrl.events.lock().unwrap(), vec!["stop", "start"]);

        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("Updated omniput (CLI 0.2.0, daemon 0.2.0)"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_update_rolls_back_to_old_and_restarts_when_ipc_times_out() {
        let root = temp_dir_for("upd-rollback");
        let install_dir = root.join("install");
        let stage_dir = root.join("new");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let old_cli = b"old-cli-bytes";
        let old_daemon = b"old-daemon-bytes";
        fs::write(install_dir.join("omniput.exe"), old_cli).unwrap();
        fs::write(install_dir.join("omniput-daemon.exe"), old_daemon).unwrap();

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
        let new_cli_path = stage_dir.join("omniput.exe");
        let new_daemon_path = stage_dir.join("omniput-daemon.exe");
        fs::write(&new_cli_path, &new_cli_bytes).unwrap();
        fs::write(&new_daemon_path, &new_daemon_bytes).unwrap();

        let pair = resolve_update_pair(&[new_cli_path, new_daemon_path]).unwrap();
        let ctrl = MockTaskCtrl::new();
        let probe = CountingProbe {
            succeed_on_attempt: usize::MAX,
            attempts: AtomicUsize::new(0),
        };
        let err = perform_windows_update(
            &pair,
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
        assert_eq!(fs::read(install_dir.join("omniput.exe")).unwrap(), old_cli);
        assert_eq!(
            fs::read(install_dir.join("omniput-daemon.exe")).unwrap(),
            old_daemon
        );
        assert!(!install_dir.join("omniput.exe.old").exists());
        assert!(!install_dir.join("omniput-daemon.exe.old").exists());
        assert_eq!(
            *ctrl.events.lock().unwrap(),
            vec!["stop", "start", "stop", "start"]
        );

        let _ = fs::remove_dir_all(&root);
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
