//! Native multi-file picker dialog for Linux and Windows.

use std::path::PathBuf;

pub fn pick_files() -> Vec<PathBuf> {
    platform::pick_files()
}

#[cfg(target_os = "linux")]
mod platform {
    use std::path::PathBuf;
    use std::process::Command;

    pub fn pick_files() -> Vec<PathBuf> {
        if let Ok(output) = Command::new("zenity")
            .args([
                "--file-selection",
                "--multiple",
                "--separator=\n",
                "--title=Send Files via omniput-drop",
            ])
            .output()
            && output.status.success()
        {
            return String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
        }

        if let Ok(output) = Command::new("kdialog")
            .args(["--getopenfilename", "--multiple", "--separate-output", "."])
            .output()
            && output.status.success()
        {
            return String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
        }

        eprintln!(
            "omniput-drop: neither zenity nor kdialog is available for file selection; use --send <PATH>"
        );
        Vec::new()
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use std::path::PathBuf;

    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OPENFILENAMEW,
    };

    pub fn pick_files() -> Vec<PathBuf> {
        let mut buf = vec![0u16; 32768];
        let filter: Vec<u16> = "All Files\0*.*\0\0".encode_utf16().collect();
        let title: Vec<u16> = "Send Files via omniput-drop"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;

        // SAFETY: `ofn` points to live buffers for the duration of `GetOpenFileNameW`.
        let ok = unsafe { GetOpenFileNameW(&raw mut ofn) };
        if ok == 0 {
            return Vec::new();
        }

        let mut parts = Vec::new();
        let mut start = 0;
        while start < buf.len() {
            let end = buf[start..]
                .iter()
                .position(|&c| c == 0)
                .map(|p| start + p)
                .unwrap_or(buf.len());
            if end == start {
                break;
            }
            parts.push(String::from_utf16_lossy(&buf[start..end]));
            start = end + 1;
        }

        match parts.as_slice() {
            [] => Vec::new(),
            [single] => vec![PathBuf::from(single)],
            [dir, rest @ ..] => {
                let base = PathBuf::from(dir);
                rest.iter().map(|name| base.join(name)).collect()
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod platform {
    use std::path::PathBuf;
    pub fn pick_files() -> Vec<PathBuf> {
        Vec::new()
    }
}
