//! Native file and folder picker dialogs for Linux and Windows.

use std::path::PathBuf;

/// Opens a multi-select image file picker dialog and returns the chosen paths.
pub fn pick_image_files() -> Vec<PathBuf> {
    platform::pick_image_files()
}

/// Opens a folder picker dialog and returns the chosen directory path.
pub fn pick_image_folder() -> Option<PathBuf> {
    platform::pick_image_folder()
}

#[cfg(target_os = "linux")]
mod platform {
    use std::path::PathBuf;
    use std::process::Command;

    pub fn pick_image_files() -> Vec<PathBuf> {
        if let Ok(output) = Command::new("zenity")
            .args([
                "--file-selection",
                "--multiple",
                "--separator=\n",
                "--title=Pin Reference Images",
                "--file-filter=Images | *.png *.jpg *.jpeg *.webp *.gif *.bmp *.tga *.ico",
                "--file-filter=All files | *",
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
            .args([
                "--getopenfilename",
                "--multiple",
                "--separate-output",
                ".",
                "*.png *.jpg *.jpeg *.webp *.gif *.bmp *.tga *.ico|Images",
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

        eprintln!(
            "omniput-ref: neither zenity nor kdialog is available for file selection; use --pin <PATH>"
        );
        Vec::new()
    }

    pub fn pick_image_folder() -> Option<PathBuf> {
        if let Ok(output) = Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                "--title=Pin Reference Folder",
            ])
            .output()
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                return Some(PathBuf::from(text));
            }
        }

        if let Ok(output) = Command::new("kdialog")
            .args(["--getexistingdirectory", "."])
            .output()
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                return Some(PathBuf::from(text));
            }
        }

        eprintln!(
            "omniput-ref: neither zenity nor kdialog is available for folder selection; use --pin <DIR>"
        );
        None
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use std::path::PathBuf;

    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OPENFILENAMEW,
    };
    use windows_sys::Win32::UI::Shell::{
        BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
        SHGetPathFromIDListW,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn pick_image_files() -> Vec<PathBuf> {
        let mut buf = vec![0u16; 32768];
        let filter: Vec<u16> = "Image Files\0*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp;*.tga;*.ico\0All Files\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title = to_wide_null("Pin Reference Images");
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;

        // SAFETY: `ofn` points to live stack/heap buffers for the duration of the modal dialog.
        let ok = unsafe { GetOpenFileNameW(&raw mut ofn) };
        if ok == 0 {
            return Vec::new();
        }

        // Parse NUL-separated strings terminated by a double NUL.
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

    pub fn pick_image_folder() -> Option<PathBuf> {
        let title = to_wide_null("Pin Reference Folder");
        let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
        bi.lpszTitle = title.as_ptr();
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;

        // SAFETY: `bi` is initialized and `SHBrowseForFolderW` returns a PIDL freed via `CoTaskMemFree`.
        let pidl = unsafe { SHBrowseForFolderW(&raw mut bi) };
        if pidl.is_null() {
            return None;
        }
        let mut path_buf = vec![0u16; 4096];
        // SAFETY: `pidl` is valid and `path_buf` has capacity for MAX_PATH+ UTF-16 units.
        let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
        unsafe {
            CoTaskMemFree(pidl as *const std::ffi::c_void);
        }
        if ok == 0 {
            return None;
        }
        let end = path_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(path_buf.len());
        let path = String::from_utf16_lossy(&path_buf[..end]);
        (!path.is_empty()).then(|| PathBuf::from(path))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod platform {
    use std::path::PathBuf;
    pub fn pick_image_files() -> Vec<PathBuf> {
        Vec::new()
    }
    pub fn pick_image_folder() -> Option<PathBuf> {
        None
    }
}
