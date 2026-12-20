//! Isolated Win32 FFI boundary for `omniput-cli`.
//!
//! This is the **only** module in `omniput-cli` where `unsafe_code` is allowed
//! (`unsafe_op_in_unsafe_fn` remains `deny`). Every Win32 API call is wrapped
//! in a small safe function or RAII guard, and every `unsafe` block carries its
//! own `// SAFETY:` justification.

use std::ffi::{OsString, c_void};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, SID_NAME_USE, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
    TokenElevation, TokenUser,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, INFINITE, OpenProcess,
    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// Error returned when launching an elevated child via UAC fails.
#[derive(Debug)]
pub(crate) enum ElevationError {
    Cancelled,
    Io(io::Error),
}

impl std::fmt::Display for ElevationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("elevation cancelled at UAC prompt"),
            Self::Io(err) => write!(f, "elevation failed: {err}"),
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a valid owned Win32 kernel handle closed once
            // on drop and cleared immediately.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

fn to_wide_nul(s: &std::ffi::OsStr) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    wide.push(0);
    wide
}

fn open_current_process_token() -> io::Result<OwnedHandle> {
    let mut token: HANDLE = null_mut();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle and `token`
    // is a valid out-pointer for `OpenProcessToken`.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedHandle(token))
    }
}

/// Returns `true` if the current process has an elevated token.
pub(crate) fn is_process_elevated() -> io::Result<bool> {
    let token = open_current_process_token()?;
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned: u32 = 0;
    // SAFETY: `token.0` is a valid `TOKEN_QUERY` handle and `elevation` is
    // valid writable storage of size `size_of::<TOKEN_ELEVATION>()`.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&raw mut elevation).cast::<c_void>(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(elevation.TokenIsElevated != 0)
    }
}

fn lookup_sid_sam_name(sid: *mut c_void) -> io::Result<String> {
    let mut name_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut use_kind: SID_NAME_USE = 0;
    // SAFETY: Queries required buffer lengths for `LookupAccountSidW`.
    unsafe {
        LookupAccountSidW(
            null(),
            sid,
            null_mut(),
            &mut name_len,
            null_mut(),
            &mut domain_len,
            &mut use_kind,
        );
    }
    if name_len == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut name_buf = vec![0u16; name_len as usize];
    let mut domain_buf = vec![0u16; (domain_len as usize).max(1)];
    // SAFETY: `sid` stays valid for the duration of the call; output buffers
    // match `name_len` and `domain_len`.
    let ok2 = unsafe {
        LookupAccountSidW(
            null(),
            sid,
            name_buf.as_mut_ptr(),
            &mut name_len,
            domain_buf.as_mut_ptr(),
            &mut domain_len,
            &mut use_kind,
        )
    };
    if ok2 == 0 {
        return Err(io::Error::last_os_error());
    }

    let name = OsString::from_wide(&name_buf[..name_len as usize])
        .to_string_lossy()
        .into_owned();
    let domain = OsString::from_wide(&domain_buf[..domain_len as usize])
        .to_string_lossy()
        .into_owned();
    if domain.is_empty() {
        Ok(name)
    } else {
        Ok(format!("{domain}\\{name}"))
    }
}

/// Resolves a string SID (e.g. `S-1-5-21-...`) to `DOMAIN\User` when the
/// local system can map it.
pub(crate) fn resolve_sid_to_sam_name(sid_str: &str) -> io::Result<String> {
    let wide = to_wide_nul(std::ffi::OsStr::new(sid_str));
    let mut sid: *mut c_void = null_mut();
    // SAFETY: `wide` is NUL-terminated UTF-16 and `sid` receives a LocalAlloc
    // buffer freed below via `LocalFree`.
    let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) };
    if ok == 0 || sid.is_null() {
        return Err(io::Error::last_os_error());
    }
    let res = lookup_sid_sam_name(sid);
    // SAFETY: `sid` was allocated by `ConvertStringSidToSidW`.
    unsafe {
        LocalFree(sid);
    }
    res
}

/// Resolves the current process user's SAM account name (`DOMAIN\User`).
pub(crate) fn current_user_sam_name() -> io::Result<String> {
    let token = open_current_process_token()?;
    let mut needed: u32 = 0;
    // SAFETY: Passing null/0 queries the required byte length into `needed`.
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed);
    }
    let mut buf = vec![0u8; (needed as usize).max(size_of::<TOKEN_USER>())];
    // SAFETY: `token.0` is valid and `buf` holds `buf.len()` writable bytes.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `GetTokenInformation(..., TokenUser, ...)` initialized `TOKEN_USER`
    // at the start of `buf`, and `buf` remains alive across `lookup_sid_sam_name`.
    let token_user = unsafe { buf.as_ptr().cast::<TOKEN_USER>().read_unaligned() };
    lookup_sid_sam_name(token_user.User.Sid)
}

/// Relaunches `exe` elevated via `ShellExecuteExW` (`runas` verb), waits for
/// the child process to exit, and returns its exit code.
pub(crate) fn run_elevated_and_wait(
    exe: &Path,
    parameters: &str,
    working_dir: Option<&Path>,
) -> Result<u32, ElevationError> {
    let verb_w = to_wide_nul(std::ffi::OsStr::new("runas"));
    let file_w = to_wide_nul(exe.as_os_str());
    let params_w = to_wide_nul(std::ffi::OsStr::new(parameters));
    let dir_w = working_dir.map(|d| to_wide_nul(d.as_os_str()));

    // SAFETY: `SHELLEXECUTEINFOW` is a Win32 C struct zero-initialized before
    // setting fields pointing to NUL-terminated UTF-16 buffers kept alive
    // across `ShellExecuteExW`.
    let mut sei: SHELLEXECUTEINFOW = unsafe { zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    sei.lpVerb = verb_w.as_ptr();
    sei.lpFile = file_w.as_ptr();
    sei.lpParameters = params_w.as_ptr();
    sei.lpDirectory = dir_w.as_ref().map_or(null(), |v| v.as_ptr());
    sei.nShow = SW_HIDE;

    // SAFETY: `sei` and all referenced wide-string buffers remain valid for the
    // duration of `ShellExecuteExW`.
    let ok = unsafe { ShellExecuteExW(&raw mut sei) };
    if ok == 0 {
        // SAFETY: `GetLastError` reads the thread-local Win32 error code.
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED {
            return Err(ElevationError::Cancelled);
        }
        return Err(ElevationError::Io(io::Error::from_raw_os_error(
            code as i32,
        )));
    }

    if sei.hProcess.is_null() || sei.hProcess == INVALID_HANDLE_VALUE {
        return Err(ElevationError::Io(io::Error::other(
            "elevated launch succeeded without returning a process handle",
        )));
    }
    let child = OwnedHandle(sei.hProcess);

    // SAFETY: `child.0` is a valid process handle owned by `child`.
    let wait_res = unsafe { WaitForSingleObject(child.0, INFINITE) };
    if wait_res != WAIT_OBJECT_0 {
        return Err(ElevationError::Io(io::Error::last_os_error()));
    }

    let mut exit_code: u32 = 1;
    // SAFETY: `child.0` has terminated and `exit_code` is writable storage.
    if unsafe { GetExitCodeProcess(child.0, &mut exit_code) } == 0 {
        return Err(ElevationError::Io(io::Error::last_os_error()));
    }
    Ok(exit_code)
}

fn normalize_win_path_for_cmp(p: &Path) -> String {
    let s = p.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.to_ascii_lowercase()
}

fn wide_nul_slice_to_os_string(slice: &[u16]) -> OsString {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    OsString::from_wide(&slice[..end])
}

fn query_process_image_path(proc_handle: &OwnedHandle) -> Option<String> {
    let mut cap = 512usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut len = buf.len() as u32;
        // SAFETY: `proc_handle.0` is a valid process handle and `buf` has
        // `len` writable UTF-16 code units.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                proc_handle.0,
                PROCESS_NAME_WIN32,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        if ok != 0 {
            let s = OsString::from_wide(&buf[..len as usize])
                .to_string_lossy()
                .into_owned();
            return Some(normalize_win_path_for_cmp(Path::new(&s)));
        }
        // SAFETY: Reads last thread-local Win32 error.
        let err = unsafe { GetLastError() };
        if err == ERROR_INSUFFICIENT_BUFFER && cap < 32_768 {
            cap *= 2;
            continue;
        }
        return None;
    }
}

/// Terminates every running process (other than the current process) whose
/// executable image path matches `exe_path`.
///
/// Used as a fallback after `schtasks /End` so binaries launched outside Task
/// Scheduler (for example `omniput-gui.exe` opened from the Start Menu or
/// installer Finish screen) do not remain locked and get renamed to
/// `C:\Config.Msi\*.rbf` during an MSI upgrade or reinstall.
pub(crate) fn terminate_processes_by_path(exe_path: &Path) -> io::Result<usize> {
    let target_norm = normalize_win_path_for_cmp(exe_path);
    let Some(target_name) = exe_path.file_name() else {
        return Ok(0);
    };
    let target_name_lower = target_name.to_string_lossy().to_ascii_lowercase();
    // SAFETY: `GetCurrentProcessId` takes no pointers and returns current PID.
    let self_pid = unsafe { GetCurrentProcessId() };

    // SAFETY: `CreateToolhelp32Snapshot` creates a process snapshot handle.
    let snap_raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap_raw == INVALID_HANDLE_VALUE || snap_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let snap = OwnedHandle(snap_raw);

    // SAFETY: `PROCESSENTRY32W` is a POD Win32 struct zero-initialized before
    // setting `dwSize`.
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    let mut terminated = 0usize;
    // SAFETY: `snap.0` is a valid snapshot and `entry.dwSize` is set.
    let mut has_more = unsafe { Process32FirstW(snap.0, &raw mut entry) } != 0;
    while has_more {
        if entry.th32ProcessID != 0 && entry.th32ProcessID != self_pid {
            let exe_name = wide_nul_slice_to_os_string(&entry.szExeFile)
                .to_string_lossy()
                .to_ascii_lowercase();
            if exe_name == target_name_lower {
                // SAFETY: Opens target PID with terminate + query access.
                let h = unsafe {
                    OpenProcess(
                        PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        entry.th32ProcessID,
                    )
                };
                if !h.is_null() && h != INVALID_HANDLE_VALUE {
                    let owned = OwnedHandle(h);
                    // Re-verify full image path after opening to guard against PID reuse.
                    if query_process_image_path(&owned).as_deref() == Some(target_norm.as_str()) {
                        // SAFETY: `owned.0` is an open handle with `PROCESS_TERMINATE`
                        // verified to point at `exe_path`.
                        if unsafe { TerminateProcess(owned.0, 0) } != 0 {
                            terminated += 1;
                        }
                    }
                }
            }
        }
        // SAFETY: Advances the process snapshot iteration.
        has_more = unsafe { Process32NextW(snap.0, &raw mut entry) } != 0;
    }
    Ok(terminated)
}

/// Waits until no running process (other than the current process) has an
/// executable image path matching `exe_path`. Returns `Ok(true)` if all
/// matching processes exited before `timeout`, or `Ok(false)` on timeout.
pub(crate) fn wait_for_process_exit_by_path(
    exe_path: &Path,
    timeout: Duration,
) -> io::Result<bool> {
    let target_norm = normalize_win_path_for_cmp(exe_path);
    let Some(target_name) = exe_path.file_name() else {
        return Ok(true);
    };
    let target_name_lower = target_name.to_string_lossy().to_ascii_lowercase();
    // SAFETY: `GetCurrentProcessId` takes no pointers and returns current PID.
    let self_pid = unsafe { GetCurrentProcessId() };
    let deadline = Instant::now() + timeout;

    loop {
        // SAFETY: `CreateToolhelp32Snapshot` creates a process snapshot handle.
        let snap_raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap_raw == INVALID_HANDLE_VALUE || snap_raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let snap = OwnedHandle(snap_raw);

        // SAFETY: `PROCESSENTRY32W` is a POD Win32 struct zero-initialized
        // before setting `dwSize`.
        let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

        let mut matched_handle: Option<OwnedHandle> = None;
        // SAFETY: `snap.0` is a valid snapshot and `entry.dwSize` is set.
        let mut has_more = unsafe { Process32FirstW(snap.0, &raw mut entry) } != 0;
        while has_more {
            if entry.th32ProcessID != 0 && entry.th32ProcessID != self_pid {
                let exe_name = wide_nul_slice_to_os_string(&entry.szExeFile)
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if exe_name == target_name_lower {
                    // SAFETY: Opens target PID with synchronize + query access.
                    let h = unsafe {
                        OpenProcess(
                            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                            0,
                            entry.th32ProcessID,
                        )
                    };
                    if !h.is_null() && h != INVALID_HANDLE_VALUE {
                        let owned = OwnedHandle(h);
                        if query_process_image_path(&owned).as_deref() == Some(target_norm.as_str())
                        {
                            matched_handle = Some(owned);
                            break;
                        }
                    }
                }
            }
            // SAFETY: Advances the process snapshot iteration.
            has_more = unsafe { Process32NextW(snap.0, &raw mut entry) } != 0;
        }
        drop(snap);

        let Some(proc_handle) = matched_handle else {
            return Ok(true);
        };

        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: `proc_handle.0` is a valid process handle with `SYNCHRONIZE`.
        let res = unsafe { WaitForSingleObject(proc_handle.0, rem_ms.max(1)) };
        if res == WAIT_TIMEOUT {
            return Ok(false);
        }
    }
}
