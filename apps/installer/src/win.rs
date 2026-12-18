//! Isolated Win32 FFI boundary for `omniput-installer`.
//!
//! Only this module allows `unsafe_code`; every Win32 handle is wrapped in an
//! RAII guard.

#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

use crate::msi::{FeatureSelection, InstalledState};

const REG_SUBKEY: &str = r"SOFTWARE\omniput";

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a valid owned Win32 kernel handle closed once.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an open HKEY returned by `RegOpenKeyExW`.
            unsafe {
                RegCloseKey(self.0);
            }
            self.0 = null_mut();
        }
    }
}

fn to_wide_nul(s: &OsStr) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    wide.push(0);
    wide
}

fn default_install_dir() -> PathBuf {
    std::env::var_os("ProgramFiles")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("omniput")
}

fn read_reg_string(key: HKEY, name: &str) -> Option<String> {
    let name_w = to_wide_nul(OsStr::new(name));
    let mut ty: REG_VALUE_TYPE = 0;
    let mut byte_len: u32 = 0;
    // SAFETY: Queries required byte size for `name_w` under open `key`.
    let rc = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            null_mut(),
            &mut ty,
            null_mut(),
            &mut byte_len,
        )
    };
    if rc != ERROR_SUCCESS || ty != REG_SZ || byte_len == 0 {
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    // SAFETY: `buf` provides at least `byte_len` writable bytes.
    let rc2 = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            null_mut(),
            &mut ty,
            buf.as_mut_ptr().cast::<u8>(),
            &mut byte_len,
        )
    };
    if rc2 != ERROR_SUCCESS {
        return None;
    }
    let len_u16 = (byte_len as usize) / 2;
    let slice = &buf[..len_u16.min(buf.len())];
    let trimmed = slice
        .iter()
        .position(|&c| c == 0)
        .map_or(slice, |nul| &slice[..nul]);
    let value = OsString::from_wide(trimmed).to_string_lossy().into_owned();
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Reads existing omniput installation metadata from `HKLM\SOFTWARE\omniput`,
/// falling back to checking `C:\Program Files\omniput\omniput-daemon.exe` so
/// pre-registry MSI installs are still detected.
pub fn detect_installed_state() -> Option<InstalledState> {
    let subkey_w = to_wide_nul(OsStr::new(REG_SUBKEY));
    let mut hkey: HKEY = null_mut();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `hkey` receives the opened handle.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if rc == ERROR_SUCCESS && !hkey.is_null() {
        let key = OwnedRegKey(hkey);
        let version = read_reg_string(key.0, "Version");
        let product_code = read_reg_string(key.0, "ProductCode");
        let install_dir = read_reg_string(key.0, "InstallDir")
            .map(PathBuf::from)
            .unwrap_or_else(default_install_dir);
        let features = FeatureSelection::detect_from_dir(&install_dir);
        return Some(InstalledState {
            version,
            product_code,
            install_dir,
            features,
        });
    }

    let dir = default_install_dir();
    if dir.join("omniput-daemon.exe").is_file() {
        let features = FeatureSelection::detect_from_dir(&dir);
        return Some(InstalledState {
            version: None,
            product_code: None,
            install_dir: dir,
            features,
        });
    }
    None
}

/// Resolves the current interactive user's SAM name (`DOMAIN\User`).
pub fn current_user_sam_name() -> Option<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = OwnedHandle(token);

    let mut needed: u32 = 0;
    // SAFETY: Queries required buffer size for `TokenUser`.
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed);
    }
    let mut buf = vec![0u8; (needed as usize).max(size_of::<TOKEN_USER>())];
    // SAFETY: `buf` holds `buf.len()` writable bytes.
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
        return None;
    }
    // SAFETY: `GetTokenInformation(..., TokenUser, ...)` initialized `TOKEN_USER`.
    let token_user = unsafe { buf.as_ptr().cast::<TOKEN_USER>().read_unaligned() };
    let sid = token_user.User.Sid;

    let mut name_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut use_kind: SID_NAME_USE = 0;
    // SAFETY: Queries buffer lengths for `LookupAccountSidW`.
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
        return None;
    }

    let mut name_buf = vec![0u16; name_len as usize];
    let mut domain_buf = vec![0u16; (domain_len as usize).max(1)];
    // SAFETY: Buffers match `name_len` and `domain_len`; `buf` keeps `sid` alive.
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
        return None;
    }
    let name = OsString::from_wide(&name_buf[..name_len as usize])
        .to_string_lossy()
        .into_owned();
    let domain = OsString::from_wide(&domain_buf[..domain_len as usize])
        .to_string_lossy()
        .into_owned();
    if name.trim().is_empty() {
        None
    } else if domain.trim().is_empty() {
        Some(name)
    } else {
        Some(format!("{domain}\\{name}"))
    }
}

#[derive(Debug)]
pub enum ElevateError {
    Cancelled,
    Io(io::Error),
}

/// Runs `msiexec.exe` elevated via UAC (`ShellExecuteExW` with `"runas"`),
/// waits for completion, and returns its exit code.
pub fn run_elevated_msiexec(parameters: &str) -> Result<u32, ElevateError> {
    let verb_w = to_wide_nul(OsStr::new("runas"));
    let file_w = to_wide_nul(OsStr::new("msiexec.exe"));
    let params_w = to_wide_nul(OsStr::new(parameters));

    // SAFETY: Zero-initialized Win32 struct referencing NUL-terminated UTF-16 buffers.
    let mut sei: SHELLEXECUTEINFOW = unsafe { zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    sei.lpVerb = verb_w.as_ptr();
    sei.lpFile = file_w.as_ptr();
    sei.lpParameters = params_w.as_ptr();
    sei.nShow = SW_HIDE;

    // SAFETY: All buffers pointed to by `sei` remain valid during `ShellExecuteExW`.
    if unsafe { ShellExecuteExW(&raw mut sei) } == 0 {
        // SAFETY: Reads thread-local Win32 error code from the failed call.
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED {
            return Err(ElevateError::Cancelled);
        }
        return Err(ElevateError::Io(io::Error::from_raw_os_error(code as i32)));
    }

    if sei.hProcess.is_null() || sei.hProcess == INVALID_HANDLE_VALUE {
        return Err(ElevateError::Io(io::Error::other(
            "msiexec.exe launched without a process handle",
        )));
    }
    let child = OwnedHandle(sei.hProcess);

    // SAFETY: `child.0` is a valid process handle owned by `child`.
    if unsafe { WaitForSingleObject(child.0, INFINITE) } != WAIT_OBJECT_0 {
        return Err(ElevateError::Io(io::Error::last_os_error()));
    }

    let mut exit_code: u32 = 1;
    // SAFETY: `child.0` has terminated and `exit_code` is writable.
    if unsafe { GetExitCodeProcess(child.0, &mut exit_code) } == 0 {
        return Err(ElevateError::Io(io::Error::last_os_error()));
    }
    Ok(exit_code)
}

/// Returns `true` when the active Windows UI language is Japanese (`LANG_JAPANESE`).
pub fn is_japanese_ui_language() -> bool {
    // SAFETY: `GetUserDefaultUILanguage` takes no pointers and returns a LANGID.
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    (lang_id & 0x03ff) == 0x11
}

/// Launches `omniput-gui.exe` in the current user session without elevation.
pub fn launch_gui(install_dir: &Path) -> io::Result<()> {
    let exe = install_dir.join("omniput-gui.exe");
    let file_w = to_wide_nul(exe.as_os_str());
    let dir_w = to_wide_nul(install_dir.as_os_str());

    // SAFETY: Zero-initialized Win32 struct referencing NUL-terminated UTF-16 buffers.
    let mut sei: SHELLEXECUTEINFOW = unsafe { zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.lpFile = file_w.as_ptr();
    sei.lpDirectory = dir_w.as_ptr();
    sei.nShow = SW_SHOWNORMAL;

    // SAFETY: All buffers pointed to by `sei` remain valid during `ShellExecuteExW`.
    if unsafe { ShellExecuteExW(&raw mut sei) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
