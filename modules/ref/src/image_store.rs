//! Image decoding, folder scanning, clipboard PNG caching, and `text/uri-list` parsing.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};

use image::RgbaImage;

use crate::state::default_cache_dir;

/// Maximum number of images imported at once from a single folder selection or drop.
pub const MAX_FOLDER_IMPORT: usize = 24;

/// Maximum decoded image bytes accepted (64 MiB) to prevent OOM on hostile/huge images.
const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tga", "ico", "pbm", "pgm", "ppm",
];

/// Returns `true` if `path` has a supported image file extension.
pub fn is_supported_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Expands a file or folder path into a sorted list of supported image files
/// (up to `max_count`).
pub fn collect_image_paths(path: &Path, max_count: usize) -> Vec<PathBuf> {
    if path.is_file() {
        return if is_supported_image_path(path) {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    if !path.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_supported_image_path(p))
        .collect();
    found.sort();
    found.truncate(max_count);
    found
}

/// Decodes an image from raw encoded bytes (PNG/JPEG/WebP/BMP/etc.) into RGBA8.
pub fn decode_image_bytes(bytes: &[u8]) -> io::Result<RgbaImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let dyn_img = reader
        .decode()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(dyn_img.to_rgba8())
}

/// Decodes an image file from disk into RGBA8.
pub fn decode_image_file(path: &Path) -> io::Result<RgbaImage> {
    let bytes = fs::read(path)?;
    decode_image_bytes(&bytes)
}

/// Saves an RGBA8 image into the per-user `ref-cache/` directory as PNG and
/// returns its path.
pub fn save_cached_png(pin_id: &str, img: &RgbaImage) -> io::Result<PathBuf> {
    let cache_dir = default_cache_dir().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "could not resolve ref-cache dir")
    })?;
    fs::create_dir_all(&cache_dir)?;
    let path = cache_dir.join(format!("{pin_id}.png"));
    img.save_with_format(&path, image::ImageFormat::Png)
        .map_err(io::Error::other)?;
    Ok(path)
}

/// Parses a `text/uri-list` payload (as delivered by Wayland D&D) into local file paths.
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

/// In-memory cache of decoded source RGBA images keyed by pin ID.
#[derive(Default)]
pub struct ImageStore {
    images: HashMap<String, RgbaImage>,
}

impl ImageStore {
    pub fn insert(&mut self, id: String, image: RgbaImage) {
        self.images.insert(id, image);
    }

    pub fn get(&self, id: &str) -> Option<&RgbaImage> {
        self.images.get(id)
    }

    pub fn remove(&mut self, id: &str) {
        self.images.remove(id);
    }

    pub fn clear(&mut self) {
        self.images.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_uri_list_decodes_spaces_and_skips_comments() {
        let raw = "# comment\r\nfile:///home/user/My%20Refs/pose%2001.png\r\nfile://localhost/tmp/test.jpg\nhttps://example.com/a.png\n";
        let paths = parse_uri_list(raw);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/My Refs/pose 01.png"),
                PathBuf::from("/tmp/test.jpg"),
            ]
        );
    }

    #[test]
    fn is_supported_image_path_matches_common_formats() {
        assert!(is_supported_image_path(Path::new("a.png")));
        assert!(is_supported_image_path(Path::new("B.JPG")));
        assert!(is_supported_image_path(Path::new("c.webp")));
        assert!(!is_supported_image_path(Path::new("notes.txt")));
        assert!(!is_supported_image_path(Path::new("noext")));
    }
}
