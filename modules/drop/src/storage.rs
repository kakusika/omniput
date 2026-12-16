//! Safe file persistence, filename sanitization, formatting, OS launch helpers,
//! and `omniput-ref` integration for `omniput-drop`.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static PART_SEQ: AtomicU64 = AtomicU64::new(1);

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tga", "ico", "pbm", "pgm", "ppm",
];

/// Returns `true` if `path` has a supported raster image extension for `omniput-ref`.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Formats a byte count into a compact human-readable label.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Strips directory components, traversal segments, and unsafe control characters
/// from an untrusted peer filename.
pub fn sanitize_file_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "received-file".to_string()
    } else {
        trimmed.chars().take(180).collect()
    }
}

/// Picks a non-colliding destination path inside `dir` (e.g. `photo (1).png`).
pub fn unique_destination_path(dir: &Path, safe_name: &str) -> PathBuf {
    let candidate = dir.join(safe_name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(safe_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(safe_name);
    let ext = path.extension().and_then(|e| e.to_str());

    for n in 1..10_000u32 {
        let numbered = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let next = dir.join(numbered);
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}-{}", PART_SEQ.fetch_add(1, Ordering::Relaxed)))
}

/// Atomically writes `bytes` to a unique safe path inside `save_dir` using a
/// `.part` temporary file cleaned up on error.
pub fn save_received_file(save_dir: &Path, raw_name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    fs::create_dir_all(save_dir)?;
    let safe_name = sanitize_file_name(raw_name);
    let dest = unique_destination_path(save_dir, &safe_name);
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = save_dir.join(format!(".omniput-drop-{}-{seq}.part", std::process::id()));

    if let Err(err) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(dest)
}

/// Opens a saved file with the OS default handler.
pub fn open_file(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn();
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
    }
}

/// Opens the containing folder for `path` in the OS file manager.
pub fn reveal_in_folder(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        let dir = path.parent().unwrap_or(path);
        let _ = Command::new("xdg-open").arg(dir).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
    }
}

/// Pins a received image in `omniput-ref`, auto-launching `omniput-ref` if needed.
pub fn pin_in_ref(path: &Path) {
    let path_owned = path.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("drop-pin-ref".into())
        .spawn(move || {
            let bin_name = if cfg!(target_os = "windows") {
                "omniput-ref.exe"
            } else {
                "omniput-ref"
            };
            let bin = env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)))
                .filter(|candidate| candidate.is_file())
                .unwrap_or_else(|| PathBuf::from(bin_name));

            let ok = Command::new(&bin)
                .arg("--pin")
                .arg(&path_owned)
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                return;
            }
            // Start `omniput-ref` daemon and retry once it binds its control endpoint.
            if Command::new(&bin).spawn().is_ok() {
                for _ in 0..12 {
                    std::thread::sleep(Duration::from_millis(60));
                    if Command::new(&bin)
                        .arg("--pin")
                        .arg(&path_owned)
                        .status()
                        .is_ok_and(|s| s.success())
                    {
                        return;
                    }
                }
            }
        });
}

/// Parses a `text/uri-list` payload (Wayland D&D) into local file paths.
#[cfg(any(target_os = "linux", test))]
pub fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed
            .strip_prefix("file://localhost")
            .or_else(|| trimmed.strip_prefix("file://"))
        else {
            continue;
        };
        if let Some(decoded) = percent_decode(rest) {
            paths.push(PathBuf::from(decoded));
        }
    }
    paths
}

#[cfg(any(target_os = "linux", test))]
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(any(target_os = "linux", test))]
const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn sanitize_file_name_blocks_traversal_and_unsafe_chars() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Users\\a\\..\\b:c.png"), "bc.png");
        assert_eq!(sanitize_file_name("..."), "received-file");
        assert_eq!(sanitize_file_name("   "), "received-file");
    }

    #[test]
    fn save_received_file_avoids_collisions_atomically() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "omniput-drop-storage-{}-{stamp}",
            std::process::id()
        ));

        let p1 = save_received_file(&dir, "ref.png", b"one").expect("save 1");
        let p2 = save_received_file(&dir, "ref.png", b"two").expect("save 2");
        assert_eq!(p1.file_name().and_then(|n| n.to_str()), Some("ref.png"));
        assert_eq!(p2.file_name().and_then(|n| n.to_str()), Some("ref (1).png"));
        assert_eq!(fs::read(&p1).unwrap(), b"one");
        assert_eq!(fs::read(&p2).unwrap(), b"two");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_uri_list_handles_spaces() {
        let raw = "file:///tmp/hello%20world.png\r\n";
        assert_eq!(parse_uri_list(raw), vec![PathBuf::from("/tmp/hello world.png")]);
    }
}
