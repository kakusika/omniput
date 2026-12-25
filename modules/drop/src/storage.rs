//! File names, sizes and the `text/uri-list` format.

use std::path::Path;
#[cfg(any(target_os = "linux", test))]
use std::path::PathBuf;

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
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "received-file".to_string()
    } else {
        trimmed.chars().take(180).collect()
    }
}

/// Parses a `text/uri-list` payload (Wayland D&D) into local file paths.
#[cfg(any(target_os = "linux", test))]
pub fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    omniput_surface::uri_list::parse_uri_list(raw)
}

/// The `text/uri-list` payload for local files.
#[cfg(any(target_os = "linux", test))]
pub fn to_uri_list<'a>(paths: impl IntoIterator<Item = &'a Path>) -> String {
    use std::fmt::Write;
    let mut list = String::new();
    for path in paths {
        list.push_str("file://");
        for &byte in path.as_os_str().as_encoded_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                list.push(char::from(byte));
            } else {
                let _ = write!(list, "%{byte:02X}");
            }
        }
        list.push_str("\r\n");
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_file_name_blocks_traversal_and_unsafe_chars() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Users\\a\\..\\b:c.png"), "bc.png");
        assert_eq!(sanitize_file_name("..."), "received-file");
        assert_eq!(sanitize_file_name("   "), "received-file");
    }

    #[test]
    fn parse_uri_list_handles_spaces() {
        let raw = "file:///tmp/hello%20world.png\r\n";
        assert_eq!(
            parse_uri_list(raw),
            vec![PathBuf::from("/tmp/hello world.png")]
        );
    }

    #[test]
    fn uri_lists_survive_a_round_trip() {
        let paths = [
            PathBuf::from("/tmp/a b#1%.png"),
            PathBuf::from("/tmp/絵.png"),
        ];
        let list = to_uri_list(paths.iter().map(PathBuf::as_path));
        assert!(list.starts_with("file:///tmp/a%20b%231%25.png\r\n"));
        assert_eq!(parse_uri_list(&list), paths);
    }
}
