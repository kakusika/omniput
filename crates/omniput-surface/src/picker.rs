//! Native file and folder picker dialogs for Linux and Windows.

use std::path::PathBuf;

/// Opens a multi-select file picker dialog (all files) and returns chosen paths.
pub fn pick_files(title: &str) -> Vec<PathBuf> {
    platform::pick_files(title, false)
}

/// Opens a multi-select image file picker dialog and returns chosen paths.
pub fn pick_image_files(title: &str) -> Vec<PathBuf> {
    platform::pick_files(title, true)
}

/// Opens a folder picker dialog and returns the chosen directory path.
pub fn pick_folder(title: &str) -> Option<PathBuf> {
    platform::pick_folder(title)
}

#[cfg(target_os = "linux")]
mod platform {
    use std::path::PathBuf;
    use std::process::Command;

    pub fn pick_files(title: &str, images_only: bool) -> Vec<PathBuf> {
        let mut zenity = Command::new("zenity");
        zenity.args([
            "--file-selection",
            "--multiple",
            "--separator=\n",
            &format!("--title={title}"),
        ]);
        if images_only {
            zenity.args([
                "--file-filter=Images | *.png *.jpg *.jpeg *.webp *.gif *.bmp *.tga *.ico",
                "--file-filter=All files | *",
            ]);
        }
        if let Ok(output) = zenity.output()
            && output.status.success()
        {
            return String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
        }

        let mut kdialog = Command::new("kdialog");
        kdialog.args(["--getopenfilename", "--multiple", "--separate-output", "."]);
        if images_only {
            kdialog.arg("*.png *.jpg *.jpeg *.webp *.gif *.bmp *.tga *.ico|Images");
        }
        if let Ok(output) = kdialog.output()
            && output.status.success()
        {
            return String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
        }

        Vec::new()
    }

    pub fn pick_folder(title: &str) -> Option<PathBuf> {
        if let Ok(output) = Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                &format!("--title={title}"),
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

    pub fn pick_files(title: &str, images_only: bool) -> Vec<PathBuf> {
        let mut buf = vec![0u16; 32768];
        let filter_str = if images_only {
            "Image Files\0*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp;*.tga;*.ico\0All Files\0*.*\0\0"
        } else {
            "All Files\0*.*\0\0"
        };
        let filter: Vec<u16> = filter_str.encode_utf16().collect();
        let title_w = to_wide_null(title);
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;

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

    pub fn pick_folder(title: &str) -> Option<PathBuf> {
        let title_w = to_wide_null(title);
        let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
        bi.lpszTitle = title_w.as_ptr();
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;

        let pidl = unsafe { SHBrowseForFolderW(&raw mut bi) };
        if pidl.is_null() {
            return None;
        }
        let mut path_buf = vec![0u16; 4096];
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
    pub fn pick_files(_title: &str, _images_only: bool) -> Vec<PathBuf> {
        Vec::new()
    }
    pub fn pick_folder(_title: &str) -> Option<PathBuf> {
        None
    }
}
