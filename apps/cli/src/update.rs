//! Update command (`omniput update <INSTALLER>`).
//!
//! - **Windows:** runs the omniput Windows installer (`.exe` directly, or
//!   `.msi` via `msiexec /i`) and waits for it to finish.
//! - **Linux:** prints package-manager / local-build guidance and service
//!   restart commands without modifying any files.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::service::CommandRunner;
#[cfg(target_os = "windows")]
use crate::service::SystemCommandRunner;

// The Windows path is compiled everywhere so its tests run on every host.

/// `msiexec` exit codes that need their own message
/// (<https://learn.microsoft.com/windows/win32/msi/error-codes>).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MSI_SUCCESS: i32 = 0;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MSI_USER_EXIT: i32 = 1602;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MSI_REBOOT_INITIATED: i32 = 1641;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MSI_REBOOT_REQUIRED: i32 = 3010;

/// Checks that `path` names an existing `.exe` or `.msi` installer and returns
/// it absolute, since `msiexec` resolves relative paths against its own directory.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn resolve_installer_path(path: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let is_supported = path.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("msi")
    });
    if !is_supported {
        return Err(format!(
            "`{}` is not an installer; pass the omniput `.exe` or `.msi` installer",
            path.display()
        ));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if !absolute.is_file() {
        return Err(format!("`{}` does not exist", absolute.display()));
    }
    Ok(absolute)
}

/// Runs the Windows installer (`.exe` directly, or `.msi` via `msiexec /i`) and
/// reports how it ended.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn run_windows_installer(
    runner: &dyn CommandRunner,
    installer: &Path,
    out: &mut dyn Write,
) -> Result<(), String> {
    let is_exe = installer
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if is_exe {
        let program = installer.to_string_lossy().into_owned();
        let result = runner
            .run(&program, &[])
            .map_err(|e| format!("failed to run `{}`: {e}", installer.display()))?;
        return match result.status_code {
            Some(0) => {
                let _ = writeln!(out, "omniput installer finished.");
                Ok(())
            }
            Some(code) => Err(format!("the installer exited with code {code}")),
            None => Err("the installer was terminated before it finished".to_string()),
        };
    }

    let args = vec!["/i".to_string(), installer.to_string_lossy().into_owned()];
    let result = runner
        .run("msiexec.exe", &args)
        .map_err(|e| format!("failed to run msiexec.exe: {e}"))?;
    match result.status_code {
        Some(MSI_SUCCESS) => {
            let _ = writeln!(out, "omniput was updated.");
            Ok(())
        }
        Some(MSI_REBOOT_REQUIRED | MSI_REBOOT_INITIATED) => {
            let _ = writeln!(
                out,
                "omniput was updated; restart Windows to finish replacing files in use."
            );
            Ok(())
        }
        Some(MSI_USER_EXIT) => Err("the update was cancelled".to_string()),
        Some(code) => Err(format!(
            "the installer failed (msiexec exit code {code}); the previous version stays installed"
        )),
        None => Err("msiexec.exe was terminated before it finished".to_string()),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn run_update_linux(
    installer: Option<&Path>,
    out: &mut dyn Write,
) -> Result<(), String> {
    if installer.is_some() {
        let _ = writeln!(
            out,
            "Note: the installer argument is ignored on Linux (`omniput update` does not replace files on Linux)."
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
    installer: Option<PathBuf>,
    out: &mut dyn Write,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let installer = installer.ok_or_else(|| {
            "pass the omniput installer to run: `omniput update <INSTALLER>`".to_string()
        })?;
        let cwd = std::env::current_dir()
            .map_err(|e| format!("cannot determine the current directory: {e}"))?;
        let installer = resolve_installer_path(&installer, &cwd)?;
        run_windows_installer(&SystemCommandRunner, &installer, out)
    }

    #[cfg(target_os = "linux")]
    {
        run_update_linux(installer.as_deref(), out)
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (installer, out);
        Err("update is only supported on Windows and Linux".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::CommandOutput;
    use std::fs;
    use std::io;
    use std::sync::Mutex;

    struct ExitWith {
        code: Option<i32>,
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl ExitWith {
        fn new(code: Option<i32>) -> Self {
            Self {
                code,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for ExitWith {
        fn run(&self, program: &str, args: &[String]) -> io::Result<CommandOutput> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_string(), args.to_vec()));
            Ok(CommandOutput {
                status_code: self.code,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn installer_path_must_be_an_existing_installer_and_becomes_absolute() {
        let dir = std::env::temp_dir().join(format!("omniput-update-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("omniput-0.2.0-x86_64.MSI"), b"msi").unwrap();
        fs::write(dir.join("omniput-0.2.0-x86_64-installer.exe"), b"exe").unwrap();
        fs::write(dir.join("notes.txt"), b"txt").unwrap();

        assert_eq!(
            resolve_installer_path(Path::new("omniput-0.2.0-x86_64.MSI"), &dir).unwrap(),
            dir.join("omniput-0.2.0-x86_64.MSI")
        );
        assert_eq!(
            resolve_installer_path(Path::new("omniput-0.2.0-x86_64-installer.exe"), &dir).unwrap(),
            dir.join("omniput-0.2.0-x86_64-installer.exe")
        );
        assert!(
            resolve_installer_path(Path::new("notes.txt"), &dir)
                .unwrap_err()
                .contains("not an installer")
        );
        assert!(
            resolve_installer_path(Path::new("missing.msi"), &dir)
                .unwrap_err()
                .contains("does not exist")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_update_runs_exe_installer_directly() {
        let installer = Path::new(r"C:\Users\alice\Downloads\omniput-0.2.0-x86_64-installer.exe");
        let ok = ExitWith::new(Some(0));
        run_windows_installer(&ok, installer, &mut Vec::new()).unwrap();
        assert_eq!(
            ok.calls.lock().unwrap()[0],
            (installer.to_string_lossy().into_owned(), Vec::new())
        );

        let failed = run_windows_installer(&ExitWith::new(Some(2)), installer, &mut Vec::new());
        assert!(failed.unwrap_err().contains("code 2"));
    }

    #[test]
    fn windows_update_runs_msiexec_and_maps_its_exit_code() {
        let installer = Path::new(r"C:\Users\alice\Downloads\omniput.msi");

        let ok = ExitWith::new(Some(MSI_SUCCESS));
        run_windows_installer(&ok, installer, &mut Vec::new()).unwrap();
        assert_eq!(
            ok.calls.lock().unwrap()[0],
            (
                "msiexec.exe".to_string(),
                vec!["/i".to_string(), installer.to_string_lossy().into_owned()]
            )
        );

        let mut reboot_out = Vec::new();
        run_windows_installer(
            &ExitWith::new(Some(MSI_REBOOT_REQUIRED)),
            installer,
            &mut reboot_out,
        )
        .unwrap();
        assert!(
            String::from_utf8(reboot_out)
                .unwrap()
                .contains("restart Windows")
        );

        let cancelled = run_windows_installer(
            &ExitWith::new(Some(MSI_USER_EXIT)),
            installer,
            &mut Vec::new(),
        );
        assert!(cancelled.unwrap_err().contains("cancelled"));
        let failed = run_windows_installer(&ExitWith::new(Some(1603)), installer, &mut Vec::new());
        assert!(failed.unwrap_err().contains("1603"));
    }

    #[test]
    fn linux_update_prints_package_manager_and_restart_guidance() {
        let mut out = Vec::new();
        run_update_linux(Some(Path::new("omniput.msi")), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ignored on Linux"));
        assert!(text.contains("omniput service restart"));
    }
}
