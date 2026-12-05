//! Canonical clipboard formats, MIME mapping, and bounded PNG normalization.

use std::io::Cursor;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use thiserror::Error;

/// Canonical plain-text UTF-8 MIME type.
pub const MIME_TEXT_UTF8: &str = "text/plain;charset=utf-8";

/// Plain-text MIME aliases advertised on Linux so XWayland and Wayland clients
/// alike recognize plain text offers.
pub const LINUX_TEXT_MIME_ALIASES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// Priority order when reading plain text from a Linux selection offer.
pub const LINUX_TEXT_READ_PRIORITY: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// Canonical HTML MIME type.
pub const MIME_HTML: &str = "text/html";

/// Priority order when reading HTML from a Linux selection offer.
pub const LINUX_HTML_READ_PRIORITY: &[&str] = &["text/html", "text/html;charset=utf-8"];

/// Canonical PNG image MIME type.
pub const MIME_IMAGE_PNG: &str = "image/png";

/// Linux password manager secret hint MIME type (`x-kde-passwordManagerHint`).
pub const MIME_SECRET_HINT: &str = "x-kde-passwordManagerHint";

/// Expected payload for [`MIME_SECRET_HINT`] when an entry is secret.
pub const SECRET_HINT_VALUE: &[u8] = b"secret";

/// PNG 8-byte file signature.
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Canonical OS-independent clipboard content formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClipboardFormat {
    Text,
    Html,
    ImagePng,
}

impl ClipboardFormat {
    /// Returns the primary MIME type associated with this canonical format.
    #[must_use]
    pub const fn primary_mime(self) -> &'static str {
        match self {
            Self::Text => MIME_TEXT_UTF8,
            Self::Html => MIME_HTML,
            Self::ImagePng => MIME_IMAGE_PNG,
        }
    }

    /// Maps an advertised Linux MIME type back to its canonical format.
    #[must_use]
    pub fn from_linux_mime(mime: &str) -> Option<Self> {
        let base = strip_mime_params(mime);
        if mime.eq_ignore_ascii_case(MIME_TEXT_UTF8)
            || LINUX_TEXT_MIME_ALIASES
                .iter()
                .any(|alias| mime.eq_ignore_ascii_case(alias))
            || base.eq_ignore_ascii_case("text/plain")
        {
            return Some(Self::Text);
        }
        if base.eq_ignore_ascii_case(MIME_HTML) {
            return Some(Self::Html);
        }
        if base.eq_ignore_ascii_case(MIME_IMAGE_PNG) {
            return Some(Self::ImagePng);
        }
        None
    }
}

/// Errors produced when validating or normalizing clipboard payloads.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FormatError {
    #[error("payload size {size} bytes exceeds max_bytes ({max_bytes})")]
    TooLarge { size: u64, max_bytes: u64 },
    #[error("decoded image size {decoded_bytes} bytes exceeds max_bytes ({max_bytes})")]
    DecodedTooLarge { decoded_bytes: u64, max_bytes: u64 },
    #[error("unsupported or invalid image data: {0}")]
    InvalidImage(String),
}

/// Strips optional `;charset=...` parameters from a MIME string.
#[must_use]
pub fn strip_mime_params(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

/// Maps a non-PNG image MIME type to an [`image::ImageFormat`] if supported.
#[must_use]
pub fn image_format_from_mime(mime: &str) -> Option<ImageFormat> {
    let base = strip_mime_params(mime).to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" | "image/jpg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::WebP),
        "image/gif" => Some(ImageFormat::Gif),
        "image/bmp" | "image/x-bmp" | "image/x-ms-bmp" => Some(ImageFormat::Bmp),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some(ImageFormat::Ico),
        "image/x-portable-pixmap"
        | "image/x-portable-bitmap"
        | "image/x-portable-graymap"
        | "image/x-portable-anymap" => Some(ImageFormat::Pnm),
        "image/x-tga" | "image/tga" => Some(ImageFormat::Tga),
        _ => None,
    }
}

/// Returns `true` if `bytes` looks like a secret hint value (`"secret"`).
#[must_use]
pub fn is_secret_hint_value(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .map(|s| s.trim_matches(|c: char| c == '\0' || c.is_whitespace()) == "secret")
        .unwrap_or(false)
}

/// Normalizes plain text bytes to valid UTF-8, enforcing `max_bytes`.
pub fn normalize_text(bytes: &[u8], max_bytes: u64) -> Result<Vec<u8>, FormatError> {
    if (bytes.len() as u64) > max_bytes {
        return Err(FormatError::TooLarge {
            size: bytes.len() as u64,
            max_bytes,
        });
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => Ok(bytes.to_vec()),
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes);
            let out = lossy.into_owned().into_bytes();
            if (out.len() as u64) > max_bytes {
                return Err(FormatError::TooLarge {
                    size: out.len() as u64,
                    max_bytes,
                });
            }
            Ok(out)
        }
    }
}

/// Normalizes HTML bytes (`text/html`) to UTF-8, enforcing `max_bytes`.
pub fn normalize_html(bytes: &[u8], max_bytes: u64) -> Result<Vec<u8>, FormatError> {
    if (bytes.len() as u64) > max_bytes {
        return Err(FormatError::TooLarge {
            size: bytes.len() as u64,
            max_bytes,
        });
    }
    // Some producers emit UTF-16LE with BOM for text/html.
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len().is_multiple_of(2) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        if let Ok(s) = String::from_utf16(&units) {
            let utf8 = s.into_bytes();
            if (utf8.len() as u64) > max_bytes {
                return Err(FormatError::TooLarge {
                    size: utf8.len() as u64,
                    max_bytes,
                });
            }
            return Ok(utf8);
        }
    }
    normalize_text(bytes, max_bytes)
}

/// Validates already-PNG bytes against signature and `max_bytes`.
pub fn validate_png_bytes(bytes: &[u8], max_bytes: u64) -> Result<Vec<u8>, FormatError> {
    if (bytes.len() as u64) > max_bytes {
        return Err(FormatError::TooLarge {
            size: bytes.len() as u64,
            max_bytes,
        });
    }
    if !bytes.starts_with(PNG_MAGIC) {
        return Err(FormatError::InvalidImage("missing PNG header".to_string()));
    }
    Ok(bytes.to_vec())
}

/// Decodes a common image format and re-encodes it as PNG, limiting both
/// decoded memory allocation and final encoded size to `max_bytes`.
pub fn normalize_image_to_png(
    bytes: &[u8],
    mime_hint: Option<&str>,
    max_bytes: u64,
) -> Result<Vec<u8>, FormatError> {
    if (bytes.len() as u64) > max_bytes {
        return Err(FormatError::TooLarge {
            size: bytes.len() as u64,
            max_bytes,
        });
    }
    if bytes.starts_with(PNG_MAGIC) {
        return Ok(bytes.to_vec());
    }

    let mut limits = Limits::default();
    limits.max_alloc = Some(max_bytes);

    let mut reader = match mime_hint.and_then(image_format_from_mime) {
        Some(fmt) => ImageReader::with_format(Cursor::new(bytes), fmt),
        None => ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| FormatError::InvalidImage(e.to_string()))?,
    };
    reader.limits(limits);

    let decoder = reader
        .into_decoder()
        .map_err(|e| map_image_err(e, max_bytes))?;
    let decoded_bytes = decoder.total_bytes();
    if decoded_bytes > max_bytes {
        return Err(FormatError::DecodedTooLarge {
            decoded_bytes,
            max_bytes,
        });
    }

    let img = DynamicImage::from_decoder(decoder).map_err(|e| map_image_err(e, max_bytes))?;
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| FormatError::InvalidImage(e.to_string()))?;

    if (out.len() as u64) > max_bytes {
        return Err(FormatError::TooLarge {
            size: out.len() as u64,
            max_bytes,
        });
    }
    Ok(out)
}

fn map_image_err(err: image::ImageError, max_bytes: u64) -> FormatError {
    if matches!(err, image::ImageError::Limits(_)) {
        FormatError::DecodedTooLarge {
            decoded_bytes: max_bytes.saturating_add(1),
            max_bytes,
        }
    } else {
        FormatError::InvalidImage(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn converts_jpeg_and_bmp_to_png() {
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(4, 4, |x, y| {
            Rgba([(x * 50) as u8, (y * 50) as u8, 128, 255])
        }));
        let mut bmp_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp_bytes), ImageFormat::Bmp)
            .unwrap();

        let png_bytes = normalize_image_to_png(&bmp_bytes, Some("image/bmp"), 1024 * 1024).unwrap();
        assert!(png_bytes.starts_with(PNG_MAGIC));

        let decoded = ImageReader::with_format(Cursor::new(&png_bytes), ImageFormat::Png)
            .decode()
            .unwrap();
        assert_eq!(decoded.width(), 4);
        assert_eq!(decoded.height(), 4);
    }

    #[test]
    fn enforces_decoded_size_limit() {
        // 100x100 RGBA image = 40,000 bytes decoded, even if BMP/PNG compressed size is smaller.
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(100, 100, |_, _| {
            Rgba([10, 20, 30, 255])
        }));
        let mut webp_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut webp_bytes), ImageFormat::WebP)
            .unwrap();
        assert!(webp_bytes.len() < 4096);

        let err = normalize_image_to_png(&webp_bytes, Some("image/webp"), 4096).unwrap_err();
        assert!(matches!(err, FormatError::DecodedTooLarge { .. }));
    }

    #[test]
    fn maps_linux_text_aliases_and_secret_hint() {
        for alias in LINUX_TEXT_MIME_ALIASES {
            assert_eq!(
                ClipboardFormat::from_linux_mime(alias),
                Some(ClipboardFormat::Text)
            );
        }
        assert_eq!(
            ClipboardFormat::from_linux_mime("text/html;charset=utf-8"),
            Some(ClipboardFormat::Html)
        );
        assert_eq!(
            ClipboardFormat::from_linux_mime("image/png"),
            Some(ClipboardFormat::ImagePng)
        );
        assert_eq!(ClipboardFormat::from_linux_mime("text/uri-list"), None);

        assert!(is_secret_hint_value(b"secret"));
        assert!(is_secret_hint_value(b"secret\0"));
        assert!(!is_secret_hint_value(b"public"));
    }
}
