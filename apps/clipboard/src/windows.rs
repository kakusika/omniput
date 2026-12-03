#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

//! Windows clipboard backend using a hidden message-only window (`HWND_MESSAGE`)
//! with `AddClipboardFormatListener` (`WM_CLIPBOARDUPDATE`) and delayed rendering
//! (`WM_RENDERFORMAT` / `WM_RENDERALLFORMATS`).
//!
//! Pure format codecs (`CF_UNICODETEXT`, `CF_HTML`, `CF_DIB`/`CF_DIBV5` <-> PNG),
//! format mapping, secret-marker handling, and bounded delayed-render logic live
//! directly in this module without `#[cfg(target_os = "windows")]` so they are
//! unit-tested on all platforms. All Win32 FFI calls are isolated in [`crate::sys`].

use std::io::Cursor;
use std::sync::mpsc;
use std::time::Duration;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use omniput_clipboard_core::{
    BackendEvent, ClipboardFormat, FetchFailure, FormatError, OutboundOsOffer, normalize_html,
    normalize_image_to_png, normalize_text, validate_png_bytes,
};

#[cfg(target_os = "windows")]
use omniput_clipboard_core::{ClipboardBackend, LocalClipboardData, LogSink, ReadSelectionError};

/// Standard Win32 `CF_DIB` clipboard format identifier.
pub(crate) const CF_DIB: u32 = 8;
/// Standard Win32 `CF_UNICODETEXT` clipboard format identifier.
pub(crate) const CF_UNICODETEXT: u32 = 13;
/// Standard Win32 `CF_DIBV5` clipboard format identifier.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const CF_DIBV5: u32 = 17;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WIN_FMT_HTML: &str = "HTML Format";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WIN_FMT_PNG: &str = "PNG";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WIN_FMT_EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WIN_FMT_CAN_INCLUDE_HISTORY: &str = "CanIncludeInClipboardHistory";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WIN_FMT_CAN_UPLOAD_CLOUD: &str = "CanUploadToCloudClipboard";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WIN_FMT_OMNIPUT_OWNER: &str = "omniput.clipboard.owner.v1";

/// Bounded wait used by `ClipboardEngine` on Windows (`4.5 s`), kept below
/// Windows's `5 s` `HungAppTimeout` so a slow/offline peer times out cleanly and
/// emits a typed `"fetch_failed"` notice before the pasting window is marked
/// unresponsive; at core's `8 MiB/s` default blob rate this transfers up to ~36 MiB.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WINDOWS_FETCH_TIMEOUT: Duration = Duration::from_millis(4_500);

/// Bounded wait inside `WM_RENDERFORMAT` (`5.0 s`), slightly exceeding
/// [`WINDOWS_FETCH_TIMEOUT`] so `ClipboardEngine::tick` emits the typed notice
/// before `WM_RENDERFORMAT` gives up and renders nothing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WINDOWS_RENDER_WAIT: Duration = Duration::from_secs(5);

/// Bounded per-format wait inside `WM_RENDERALLFORMATS` during shutdown (`2.0 s`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const WINDOWS_RENDER_ALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum decoded RGBA byte budget (`128 MiB`) when expanding a PNG into an
/// uncompressed 32-bpp `CF_DIB` for legacy Windows paste targets.
pub(crate) const MAX_DIB_DECODED_BYTES: u64 = 128 * 1024 * 1024;

/// Non-busy stepped backoff delays (ms) when `OpenClipboard` contends with
/// another process holding the system clipboard (~337 ms total).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const OPEN_CLIPBOARD_BACKOFF_MS: &[u32] = &[2, 5, 10, 15, 25, 40, 60, 80, 100];

/// Little-endian 32-bit zero value written for `CanIncludeInClipboardHistory`,
/// `CanUploadToCloudClipboard`, and `ExcludeClipboardContentFromMonitorProcessing`.
pub(crate) const WIN_SECRET_DWORD_ZERO: [u8; 4] = 0u32.to_le_bytes();

/// Registered Win32 clipboard format IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WinFormatIds {
    pub(crate) html: u32,
    pub(crate) png: u32,
    pub(crate) exclude_monitor: u32,
    pub(crate) can_history: u32,
    pub(crate) can_cloud: u32,
    pub(crate) owner_marker: u32,
}

/// Native Win32 clipboard representation corresponding to a canonical format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WinNativeFormat {
    UnicodeText,
    Html,
    Png,
    Dib,
}

/// Decodes raw `CF_UNICODETEXT` bytes (UTF-16LE with optional NUL terminator)
/// into normalized UTF-8 bounded by `max_bytes`.
pub(crate) fn cf_unicodetext_to_utf8(raw: &[u8], max_bytes: u64) -> Result<Vec<u8>, FormatError> {
    let even_len = raw.len() & !1;
    let mut units = Vec::with_capacity(even_len / 2);
    for chunk in raw[..even_len].as_chunks::<2>().0 {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let text = String::from_utf16_lossy(&units);
    normalize_text(text.as_bytes(), max_bytes)
}

/// Encodes UTF-8 bytes into NUL-terminated UTF-16LE bytes for `CF_UNICODETEXT`.
#[must_use]
pub(crate) fn utf8_to_cf_unicodetext(utf8: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(utf8);
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for u in text.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Encodes a plain UTF-8 `text/html` fragment into Windows `CF_HTML` (`HTML Format`)
/// with 10-digit byte offsets.
#[must_use]
pub(crate) fn fragment_to_cf_html(fragment_utf8: &[u8]) -> Vec<u8> {
    let frag_str = String::from_utf8_lossy(fragment_utf8);
    let trimmed = frag_str.trim_end_matches('\0');
    let lower = trimmed.to_ascii_lowercase();

    let (body, rel_frag_start, rel_frag_end) = if lower.contains("<html")
        && let Some(body_open_start) = lower.find("<body")
        && let Some(body_open_rel_end) = lower[body_open_start..].find('>')
        && let Some(body_close_start) = lower.rfind("</body>")
        && body_open_start + body_open_rel_end < body_close_start
    {
        let content_start = body_open_start + body_open_rel_end + 1;
        let content = &trimmed[content_start..body_close_start];
        if let (Some(sf), Some(ef)) = (
            content.find("<!--StartFragment-->"),
            content.find("<!--EndFragment-->"),
        ) && sf + "<!--StartFragment-->".len() <= ef
        {
            let abs_sf = content_start + sf + "<!--StartFragment-->".len();
            let abs_ef = content_start + ef;
            (trimmed.to_string(), abs_sf, abs_ef)
        } else {
            let prefix = &trimmed[..content_start];
            let suffix = &trimmed[body_close_start..];
            let start_marker = "<!--StartFragment-->";
            let end_marker = "<!--EndFragment-->";
            let mut combined =
                String::with_capacity(trimmed.len() + start_marker.len() + end_marker.len());
            combined.push_str(prefix);
            combined.push_str(start_marker);
            let sf = combined.len();
            combined.push_str(content);
            let ef = combined.len();
            combined.push_str(end_marker);
            combined.push_str(suffix);
            (combined, sf, ef)
        }
    } else {
        let prefix = "<html>\r\n<body>\r\n<!--StartFragment-->";
        let suffix = "<!--EndFragment-->\r\n</body>\r\n</html>";
        let mut combined = String::with_capacity(prefix.len() + trimmed.len() + suffix.len());
        combined.push_str(prefix);
        let sf = combined.len();
        combined.push_str(trimmed);
        let ef = combined.len();
        combined.push_str(suffix);
        (combined, sf, ef)
    };

    // Fixed-width 105-byte CF_HTML header (`{:010}` byte offsets).
    const HEADER_LEN: usize = 105;
    let start_html = HEADER_LEN;
    let end_html = HEADER_LEN + body.len();
    let start_frag = HEADER_LEN + rel_frag_start;
    let end_frag = HEADER_LEN + rel_frag_end;

    let header = format!(
        "Version:0.9\r\n\
StartHTML:{start_html:010}\r\n\
EndHTML:{end_html:010}\r\n\
StartFragment:{start_frag:010}\r\n\
EndFragment:{end_frag:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER_LEN);

    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body.as_bytes());
    out.push(0);
    out
}

/// Decodes Windows `CF_HTML` (`HTML Format`) bytes into a plain UTF-8 `text/html`
/// fragment bounded by `max_bytes`.
pub(crate) fn cf_html_to_fragment(raw: &[u8], max_bytes: u64) -> Result<Vec<u8>, FormatError> {
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };

    let mut start_html: Option<usize> = None;
    let mut end_html: Option<usize> = None;
    let mut start_frag: Option<usize> = None;
    let mut end_frag: Option<usize> = None;

    // Header lines precede the HTML payload (`<`).
    let header_end = trimmed
        .iter()
        .position(|&b| b == b'<')
        .unwrap_or(trimmed.len());
    if let Ok(header_str) = std::str::from_utf8(&trimmed[..header_end]) {
        for line in header_str.lines() {
            let line = line.trim_end_matches('\r');
            let Some((key, val)) = line.split_once(':') else {
                continue;
            };
            let Ok(num) = val.trim().parse::<usize>() else {
                continue;
            };
            match key.trim() {
                "StartHTML" => start_html = Some(num),
                "EndHTML" => end_html = Some(num),
                "StartFragment" => start_frag = Some(num),
                "EndFragment" => end_frag = Some(num),
                _ => {}
            }
        }
    }

    let extracted = if let (Some(sf), Some(ef)) = (start_frag, end_frag)
        && sf <= ef
        && ef <= trimmed.len()
    {
        &trimmed[sf..ef]
    } else if let Some(slice) = extract_between_html_markers(trimmed) {
        slice
    } else if let (Some(sh), Some(eh)) = (start_html, end_html)
        && sh <= eh
        && eh <= trimmed.len()
    {
        &trimmed[sh..eh]
    } else if header_end < trimmed.len() {
        &trimmed[header_end..]
    } else {
        trimmed
    };

    normalize_html(extracted, max_bytes)
}

fn extract_between_html_markers(bytes: &[u8]) -> Option<&[u8]> {
    let start_tag = b"<!--StartFragment-->";
    let end_tag = b"<!--EndFragment-->";
    let sf = bytes
        .windows(start_tag.len())
        .position(|w| w == start_tag)?;
    let content_start = sf + start_tag.len();
    let ef_rel = bytes[content_start..]
        .windows(end_tag.len())
        .position(|w| w == end_tag)?;
    Some(&bytes[content_start..content_start + ef_rel])
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let s = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32_le(bytes: &[u8], off: usize) -> Option<i32> {
    let s = bytes.get(off..off + 4)?;
    Some(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn extract_masked_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let shifted_mask = mask >> shift;
    let bits = shifted_mask.count_ones();
    if bits == 0 {
        return 0;
    }
    let val = (pixel & mask) >> shift;
    if bits >= 8 {
        ((val >> (bits - 8)) & 0xFF) as u8
    } else {
        let max_val = (1u32 << bits) - 1;
        ((val * 255 + max_val / 2) / max_val) as u8
    }
}

/// Converts Windows `CF_DIB` / `CF_DIBV5` bytes (header, optional masks/palette,
/// and pixel rows, bottom-up or top-down) into normalized PNG bytes bounded by
/// `max_bytes` for both decoded memory and final encoded output.
pub(crate) fn dib_to_png(dib_bytes: &[u8], max_bytes: u64) -> Result<Vec<u8>, FormatError> {
    if dib_bytes.len() < 12 {
        return Err(FormatError::InvalidImage(
            "truncated DIB header".to_string(),
        ));
    }
    let bi_size = read_u32_le(dib_bytes, 0)
        .ok_or_else(|| FormatError::InvalidImage("missing DIB header size".to_string()))?
        as usize;

    // Legacy OS/2 BITMAPCOREHEADER (12 bytes): wrap with BITMAPFILEHEADER and delegate.
    if bi_size == 12 {
        let width = read_u16_le(dib_bytes, 4).unwrap_or(0) as u64;
        let height = read_u16_le(dib_bytes, 6).unwrap_or(0) as u64;
        let bpp = read_u16_le(dib_bytes, 10).unwrap_or(0);
        let decoded = width
            .checked_mul(height)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| FormatError::InvalidImage("DIB dimensions overflow".to_string()))?;
        if decoded == 0 {
            return Err(FormatError::InvalidImage("zero DIB dimensions".to_string()));
        }
        if decoded > max_bytes {
            return Err(FormatError::DecodedTooLarge {
                decoded_bytes: decoded,
                max_bytes,
            });
        }
        let palette_entries = if bpp <= 8 { 1usize << bpp } else { 0 };
        let pixel_off = bi_size + palette_entries * 3;
        return dib_via_bmp_file(dib_bytes, pixel_off, max_bytes);
    }

    if bi_size < 40 || dib_bytes.len() < bi_size {
        return Err(FormatError::InvalidImage(format!(
            "invalid or truncated DIB header (biSize={bi_size}, len={})",
            dib_bytes.len()
        )));
    }

    let bi_width = read_i32_le(dib_bytes, 4).unwrap();
    let bi_height = read_i32_le(dib_bytes, 8).unwrap();
    let bi_planes = read_u16_le(dib_bytes, 12).unwrap();
    let bi_bit_count = read_u16_le(dib_bytes, 14).unwrap();
    let bi_compression = read_u32_le(dib_bytes, 16).unwrap();
    let bi_clr_used = read_u32_le(dib_bytes, 32).unwrap();

    if bi_planes != 1 {
        return Err(FormatError::InvalidImage(format!(
            "unsupported DIB plane count {bi_planes}"
        )));
    }
    let width = u32::try_from(bi_width)
        .ok()
        .filter(|&w| w > 0)
        .ok_or_else(|| FormatError::InvalidImage(format!("invalid DIB width {bi_width}")))?;
    let height = bi_height.unsigned_abs();
    if height == 0 {
        return Err(FormatError::InvalidImage("zero DIB height".to_string()));
    }
    let decoded_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| FormatError::InvalidImage("DIB dimensions overflow".to_string()))?;
    if decoded_bytes > max_bytes {
        return Err(FormatError::DecodedTooLarge {
            decoded_bytes,
            max_bytes,
        });
    }

    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;

    let extra_masks = if bi_size == 40 {
        match bi_compression {
            BI_BITFIELDS => 12usize,
            BI_ALPHABITFIELDS => 16usize,
            _ => 0usize,
        }
    } else {
        0usize
    };
    let palette_entries = if bi_clr_used > 0 {
        bi_clr_used as usize
    } else if bi_bit_count <= 8 {
        1usize << bi_bit_count
    } else {
        0usize
    };
    let pixel_offset = bi_size
        .checked_add(extra_masks)
        .and_then(|v| v.checked_add(palette_entries.saturating_mul(4)))
        .ok_or_else(|| FormatError::InvalidImage("DIB pixel offset overflow".to_string()))?;

    if pixel_offset > dib_bytes.len() {
        return Err(FormatError::InvalidImage(
            "DIB truncated before pixel data".to_string(),
        ));
    }

    let top_down = bi_height < 0;
    let pixels = &dib_bytes[pixel_offset..];

    if bi_bit_count == 24 && bi_compression == BI_RGB {
        let row_bytes = (width as usize) * 3;
        let stride = (row_bytes + 3) & !3;
        let needed = stride
            .checked_mul(height as usize)
            .ok_or_else(|| FormatError::InvalidImage("DIB stride overflow".to_string()))?;
        if pixels.len() < needed {
            return Err(FormatError::InvalidImage(
                "truncated 24-bpp DIB pixel buffer".to_string(),
            ));
        }
        let mut rgba = vec![0u8; decoded_bytes as usize];
        for y in 0..height as usize {
            let src_row = if top_down { y } else { height as usize - 1 - y };
            let src = &pixels[src_row * stride..src_row * stride + row_bytes];
            let dst = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
            for (px_in, px_out) in src
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                px_out[0] = px_in[2];
                px_out[1] = px_in[1];
                px_out[2] = px_in[0];
                px_out[3] = 255;
            }
        }
        return encode_rgba_to_png(width, height, rgba, max_bytes);
    }

    if bi_bit_count == 32 && matches!(bi_compression, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) {
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| FormatError::InvalidImage("DIB stride overflow".to_string()))?;
        let needed = stride
            .checked_mul(height as usize)
            .ok_or_else(|| FormatError::InvalidImage("DIB stride overflow".to_string()))?;
        if pixels.len() < needed {
            return Err(FormatError::InvalidImage(
                "truncated 32-bpp DIB pixel buffer".to_string(),
            ));
        }

        let (r_mask, g_mask, b_mask, a_mask, has_explicit_alpha_mask) = if bi_compression == BI_RGB
        {
            (
                0x00FF_0000u32,
                0x0000_FF00u32,
                0x0000_00FFu32,
                0xFF00_0000u32,
                false,
            )
        } else if bi_size >= 52 {
            let r = read_u32_le(dib_bytes, 40).unwrap();
            let g = read_u32_le(dib_bytes, 44).unwrap();
            let b = read_u32_le(dib_bytes, 48).unwrap();
            let a = if bi_size >= 56 {
                read_u32_le(dib_bytes, 52).unwrap()
            } else {
                0
            };
            (r, g, b, a, a != 0)
        } else {
            // biSize == 40 with BI_BITFIELDS / BI_ALPHABITFIELDS masks right after header.
            let r = read_u32_le(dib_bytes, 40)
                .ok_or_else(|| FormatError::InvalidImage("truncated DIB masks".to_string()))?;
            let g = read_u32_le(dib_bytes, 44)
                .ok_or_else(|| FormatError::InvalidImage("truncated DIB masks".to_string()))?;
            let b = read_u32_le(dib_bytes, 48)
                .ok_or_else(|| FormatError::InvalidImage("truncated DIB masks".to_string()))?;
            let a = if bi_compression == BI_ALPHABITFIELDS {
                read_u32_le(dib_bytes, 52).ok_or_else(|| {
                    FormatError::InvalidImage("truncated DIB alpha mask".to_string())
                })?
            } else {
                0
            };
            (r, g, b, a, a != 0)
        };

        let mut rgba = vec![0u8; decoded_bytes as usize];
        let mut any_nonzero_alpha = false;
        for y in 0..height as usize {
            let src_row = if top_down { y } else { height as usize - 1 - y };
            let src = &pixels[src_row * stride..(src_row + 1) * stride];
            let dst = &mut rgba[y * stride..(y + 1) * stride];
            for (px_in, px_out) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                let raw = u32::from_le_bytes(*px_in);
                px_out[0] = extract_masked_channel(raw, r_mask);
                px_out[1] = extract_masked_channel(raw, g_mask);
                px_out[2] = extract_masked_channel(raw, b_mask);
                if a_mask == 0 {
                    px_out[3] = 255;
                } else {
                    let a = extract_masked_channel(raw, a_mask);
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    px_out[3] = a;
                }
            }
        }
        // Classic Win32 GDI 32-bpp BI_RGB DIBs leave the 4th byte as 0 for XRGB.
        // Only treat alpha as opaque if there was no explicit V4/V5 alpha mask
        // and every pixel had alpha == 0.
        if !has_explicit_alpha_mask && a_mask != 0 && !any_nonzero_alpha {
            for px in rgba.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
        return encode_rgba_to_png(width, height, rgba, max_bytes);
    }

    // Fallback for indexed (1/4/8 bpp), 16-bpp, or RLE DIBs: prepend BITMAPFILEHEADER.
    dib_via_bmp_file(dib_bytes, pixel_offset, max_bytes)
}

fn dib_via_bmp_file(
    dib_bytes: &[u8],
    pixel_offset: usize,
    max_bytes: u64,
) -> Result<Vec<u8>, FormatError> {
    let total_size = u32::try_from(14usize.saturating_add(dib_bytes.len()))
        .map_err(|_| FormatError::InvalidImage("DIB exceeds 4 GiB BMP file limit".to_string()))?;
    let bf_off_bits = u32::try_from(14usize.saturating_add(pixel_offset))
        .map_err(|_| FormatError::InvalidImage("DIB pixel offset overflow".to_string()))?;
    let mut bmp = Vec::with_capacity(14 + dib_bytes.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&total_size.to_le_bytes());
    bmp.extend_from_slice(&0u16.to_le_bytes());
    bmp.extend_from_slice(&0u16.to_le_bytes());
    bmp.extend_from_slice(&bf_off_bits.to_le_bytes());
    bmp.extend_from_slice(dib_bytes);
    normalize_image_to_png(&bmp, Some("image/bmp"), max_bytes)
}

fn encode_rgba_to_png(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    max_bytes: u64,
) -> Result<Vec<u8>, FormatError> {
    let img_buf = RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| FormatError::InvalidImage("invalid RGBA buffer dimensions".to_string()))?;
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img_buf)
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| FormatError::InvalidImage(e.to_string()))?;
    if (out.len() as u64) > max_bytes {
        return Err(FormatError::TooLarge {
            size: out.len() as u64,
            max_bytes,
        });
    }
    Ok(out)
}

/// Converts PNG bytes into a 32-bpp bottom-up `BI_RGB` `CF_DIB` (`BITMAPINFOHEADER`
/// + BGRA pixels) bounded by `max_decoded_bytes`.
pub(crate) fn png_to_dib(png_bytes: &[u8], max_decoded_bytes: u64) -> Result<Vec<u8>, FormatError> {
    let _ = validate_png_bytes(png_bytes, max_decoded_bytes)?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(max_decoded_bytes);

    let mut reader = ImageReader::with_format(Cursor::new(png_bytes), ImageFormat::Png);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|e| map_png_decode_err(e, max_decoded_bytes))?;
    let decoded_bytes = decoder.total_bytes();
    if decoded_bytes > max_decoded_bytes {
        return Err(FormatError::DecodedTooLarge {
            decoded_bytes,
            max_bytes: max_decoded_bytes,
        });
    }

    let img = DynamicImage::from_decoder(decoder)
        .map_err(|e| map_png_decode_err(e, max_decoded_bytes))?;
    let rgba = img.to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    if width == 0 || height == 0 {
        return Err(FormatError::InvalidImage("zero PNG dimensions".to_string()));
    }
    let pixel_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| FormatError::InvalidImage("PNG dimensions overflow".to_string()))?;
    let total_dib = pixel_bytes
        .checked_add(40)
        .ok_or_else(|| FormatError::InvalidImage("DIB size overflow".to_string()))?;
    if total_dib > max_decoded_bytes {
        return Err(FormatError::DecodedTooLarge {
            decoded_bytes: total_dib,
            max_bytes: max_decoded_bytes,
        });
    }
    let bi_size_image = u32::try_from(pixel_bytes)
        .map_err(|_| FormatError::InvalidImage("DIB exceeds 4 GiB".to_string()))?;

    let mut out = Vec::with_capacity(total_dib as usize);
    // BITMAPINFOHEADER (40 bytes), positive height => bottom-up.
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&bi_size_image.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let raw = rgba.as_raw();
    let row_len = (width as usize) * 4;
    for y in (0..height as usize).rev() {
        let row = &raw[y * row_len..(y + 1) * row_len];
        for px in row.as_chunks::<4>().0 {
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
            out.push(px[3]); // A
        }
    }
    Ok(out)
}

fn map_png_decode_err(err: image::ImageError, max_bytes: u64) -> FormatError {
    if matches!(err, image::ImageError::Limits(_)) {
        FormatError::DecodedTooLarge {
            decoded_bytes: max_bytes.saturating_add(1),
            max_bytes,
        }
    } else {
        FormatError::InvalidImage(err.to_string())
    }
}

/// Returns `true` when `bytes` represents a Windows `DWORD` equal to `0`.
#[must_use]
pub(crate) fn is_dword_zero(bytes: &[u8]) -> bool {
    if bytes.len() >= 4 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 0
    } else {
        bytes == [0]
    }
}

/// Evaluates Windows secret clipboard markers (`ExcludeClipboardContentFromMonitorProcessing`,
/// `CanIncludeInClipboardHistory == 0`, `CanUploadToCloudClipboard == 0`).
#[must_use]
pub(crate) fn detect_win_secret(
    has_exclude_monitor: bool,
    can_history: Option<&[u8]>,
    can_cloud: Option<&[u8]>,
) -> bool {
    has_exclude_monitor
        || can_history.is_some_and(is_dword_zero)
        || can_cloud.is_some_and(is_dword_zero)
}

/// Maps a Win32 clipboard format ID back to its canonical protocol format and
/// native Win32 representation.
#[must_use]
pub(crate) fn map_win_format_id(
    format_id: u32,
    ids: &WinFormatIds,
) -> Option<(ClipboardFormat, WinNativeFormat)> {
    if format_id == CF_UNICODETEXT {
        Some((ClipboardFormat::Text, WinNativeFormat::UnicodeText))
    } else if format_id == ids.html {
        Some((ClipboardFormat::Html, WinNativeFormat::Html))
    } else if format_id == ids.png {
        Some((ClipboardFormat::ImagePng, WinNativeFormat::Png))
    } else if format_id == CF_DIB {
        Some((ClipboardFormat::ImagePng, WinNativeFormat::Dib))
    } else {
        None
    }
}

/// Converts a canonical protocol payload (`Text` UTF-8, `Html` fragment, or
/// `ImagePng`) into its Win32 clipboard format bytes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn convert_canonical_to_win_payload(
    native: WinNativeFormat,
    canonical_bytes: &[u8],
    max_dib_bytes: u64,
) -> Result<Vec<u8>, String> {
    match native {
        WinNativeFormat::UnicodeText => Ok(utf8_to_cf_unicodetext(canonical_bytes)),
        WinNativeFormat::Html => Ok(fragment_to_cf_html(canonical_bytes)),
        WinNativeFormat::Png => validate_png_bytes(canonical_bytes, max_dib_bytes)
            .map_err(|e| format!("invalid PNG payload: {e}")),
        WinNativeFormat::Dib => png_to_dib(canonical_bytes, max_dib_bytes)
            .map_err(|e| format!("PNG->DIB conversion failed: {e}")),
    }
}

/// A planned Win32 clipboard format entry: `(format_id, Some(eager_bytes) | None /* delayed */)`.
pub(crate) type WinOfferEntry = (u32, Option<Vec<u8>>);

/// Builds the ordered list of `(win_format_id, Option<bytes>)` entries for an
/// [`OutboundOsOffer`]. `Some(bytes)` is written eagerly; `None` registers
/// delayed rendering (`SetClipboardData(fmt, NULL)`).
pub(crate) fn build_clipboard_entries_for_offer(
    offer: &OutboundOsOffer,
    ids: &WinFormatIds,
    owner_pid: u32,
    max_dib_bytes: u64,
) -> Result<Vec<WinOfferEntry>, String> {
    let mut entries = Vec::new();
    entries.push((ids.owner_marker, Some(owner_pid.to_le_bytes().to_vec())));

    if offer.secret {
        entries.push((ids.exclude_monitor, Some(WIN_SECRET_DWORD_ZERO.to_vec())));
        entries.push((ids.can_history, Some(WIN_SECRET_DWORD_ZERO.to_vec())));
        entries.push((ids.can_cloud, Some(WIN_SECRET_DWORD_ZERO.to_vec())));
    }

    for (fmt, _) in &offer.formats {
        let inline = offer.inline_payloads.get(fmt);
        match fmt {
            ClipboardFormat::Text => {
                let data = inline.map(|b| utf8_to_cf_unicodetext(b));
                entries.push((CF_UNICODETEXT, data));
            }
            ClipboardFormat::Html => {
                let data = inline.map(|b| fragment_to_cf_html(b));
                entries.push((ids.html, data));
            }
            ClipboardFormat::ImagePng => {
                if let Some(png_bytes) = inline {
                    let _ = validate_png_bytes(png_bytes, max_dib_bytes)
                        .map_err(|e| format!("invalid inline PNG: {e}"))?;
                    let dib_bytes = png_to_dib(png_bytes, max_dib_bytes)
                        .map_err(|e| format!("inline PNG->DIB conversion failed: {e}"))?;
                    entries.push((ids.png, Some(png_bytes.clone())));
                    entries.push((CF_DIB, Some(dib_bytes)));
                } else {
                    entries.push((ids.png, None));
                    entries.push((CF_DIB, None));
                }
            }
        }
    }

    Ok(entries)
}

/// Fetches a canonical clipboard payload for a delayed-render request using
/// inline/cached bytes if available, otherwise requesting from the engine with a
/// bounded wait (`wait_bound`).
pub(crate) fn render_format_with_deadline(
    offer_id: u64,
    format: ClipboardFormat,
    inline: Option<&[u8]>,
    cached: Option<&[u8]>,
    events_tx: &mpsc::Sender<BackendEvent>,
    wait_bound: Duration,
) -> Result<Vec<u8>, FetchFailure> {
    if let Some(bytes) = cached {
        return Ok(bytes.to_vec());
    }
    if let Some(bytes) = inline {
        return Ok(bytes.to_vec());
    }
    let (reply_tx, reply_rx) = mpsc::channel();
    events_tx
        .send(BackendEvent::FetchFormat {
            offer_id,
            format,
            reply: reply_tx,
        })
        .map_err(|_| FetchFailure::Disconnected)?;
    reply_rx.recv_timeout(wait_bound).map_err(|err| match err {
        mpsc::RecvTimeoutError::Timeout => FetchFailure::TimedOut,
        mpsc::RecvTimeoutError::Disconnected => FetchFailure::Disconnected,
    })?
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::BTreeMap;
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};

    use crate::sys::{
        RawReadError, WM_APP_SHUTDOWN, WM_APP_WAKE, WinWindowHandler, clear_clipboard_if_owner,
        get_clipboard_owner, post_window_message, read_clipboard_raw, register_clipboard_format,
        run_clipboard_window_loop, write_clipboard_entries,
    };

    use super::*;

    enum WinCmd {
        SetRemoteOffer {
            offer: OutboundOsOffer,
            entries: Vec<(u32, Option<Vec<u8>>)>,
            reply: mpsc::Sender<Result<(), String>>,
        },
        ClearRemoteOffer {
            reply: mpsc::Sender<Result<(), String>>,
        },
    }

    struct ActiveWinOffer {
        offer: OutboundOsOffer,
        cached_canonical: BTreeMap<ClipboardFormat, Vec<u8>>,
        entries_template: Vec<(u32, Option<Vec<u8>>)>,
    }

    struct WinWindowState {
        ids: WinFormatIds,
        events_tx: mpsc::Sender<BackendEvent>,
        cmd_rx: mpsc::Receiver<WinCmd>,
        logger: LogSink,
        active_offer: Option<ActiveWinOffer>,
    }

    impl WinWindowState {
        fn fetch_canonical_for_render(
            &mut self,
            format: ClipboardFormat,
            wait_bound: Duration,
        ) -> Result<Vec<u8>, FetchFailure> {
            let Some(active) = self.active_offer.as_mut() else {
                return Err(FetchFailure::Gone);
            };
            let offer_id = active.offer.offer_id;
            let res = render_format_with_deadline(
                offer_id,
                format,
                active.offer.inline_payloads.get(&format).map(Vec::as_slice),
                active.cached_canonical.get(&format).map(Vec::as_slice),
                &self.events_tx,
                wait_bound,
            );
            if let Ok(ref bytes) = res {
                active.cached_canonical.insert(format, bytes.clone());
            }
            res
        }
    }

    impl WinWindowHandler for WinWindowState {
        fn on_clipboard_update(&mut self, has_formats: bool) {
            if has_formats {
                let _ = self.events_tx.send(BackendEvent::LocalSelectionChanged);
            } else {
                let _ = self.events_tx.send(BackendEvent::LocalSelectionCleared);
            }
        }

        fn on_render_format(&mut self, format_id: u32) -> Option<Vec<u8>> {
            let (canonical_fmt, native) = map_win_format_id(format_id, &self.ids)?;
            match self.fetch_canonical_for_render(canonical_fmt, WINDOWS_RENDER_WAIT) {
                Ok(canonical) => {
                    match convert_canonical_to_win_payload(
                        native,
                        &canonical,
                        MAX_DIB_DECODED_BYTES,
                    ) {
                        Ok(win_bytes) => Some(win_bytes),
                        Err(err) => {
                            (self.logger)(&format!(
                                "clipboard: failed to convert {canonical_fmt:?} for WM_RENDERFORMAT: {err}"
                            ));
                            None
                        }
                    }
                }
                Err(err) => {
                    (self.logger)(&format!(
                        "clipboard: WM_RENDERFORMAT({canonical_fmt:?}) failed: {err}"
                    ));
                    None
                }
            }
        }

        fn on_render_all_formats(&mut self) -> Vec<(u32, Vec<u8>)> {
            let Some(active) = self.active_offer.take() else {
                return Vec::new();
            };
            let mut out = Vec::with_capacity(active.entries_template.len());
            let mut cached = active.cached_canonical;
            for (fmt_id, eager) in active.entries_template {
                if let Some(bytes) = eager {
                    out.push((fmt_id, bytes));
                    continue;
                }
                let Some((canonical_fmt, native)) = map_win_format_id(fmt_id, &self.ids) else {
                    continue;
                };
                let fetched = render_format_with_deadline(
                    active.offer.offer_id,
                    canonical_fmt,
                    active
                        .offer
                        .inline_payloads
                        .get(&canonical_fmt)
                        .map(Vec::as_slice),
                    cached.get(&canonical_fmt).map(Vec::as_slice),
                    &self.events_tx,
                    WINDOWS_RENDER_ALL_TIMEOUT,
                );
                if let Ok(canonical) = fetched {
                    cached.insert(canonical_fmt, canonical.clone());
                    if let Ok(win_bytes) =
                        convert_canonical_to_win_payload(native, &canonical, MAX_DIB_DECODED_BYTES)
                    {
                        out.push((fmt_id, win_bytes));
                    }
                }
            }
            out
        }

        fn on_wake(&mut self, hwnd_raw: usize) {
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    WinCmd::SetRemoteOffer {
                        offer,
                        entries,
                        reply,
                    } => {
                        let res = write_clipboard_entries(hwnd_raw, &entries);
                        if res.is_ok() {
                            self.active_offer = Some(ActiveWinOffer {
                                offer,
                                cached_canonical: BTreeMap::new(),
                                entries_template: entries,
                            });
                        }
                        let _ = reply.send(res);
                    }
                    WinCmd::ClearRemoteOffer { reply } => {
                        self.active_offer = None;
                        let res = clear_clipboard_if_owner(hwnd_raw);
                        let _ = reply.send(res);
                    }
                }
            }
        }
    }

    /// Synchronous [`ClipboardBackend`] implementation for Windows backed by a
    /// dedicated message-only window (`HWND_MESSAGE`) thread.
    pub struct WindowsClipboardBackend {
        ids: WinFormatIds,
        hwnd_raw: usize,
        cmd_tx: mpsc::Sender<WinCmd>,
        worker_thread: Option<JoinHandle<()>>,
    }

    impl WindowsClipboardBackend {
        /// Registers Win32 clipboard formats and spawns the message-only
        /// clipboard listener/owner window thread.
        pub fn connect(logger: LogSink) -> Result<(Self, mpsc::Receiver<BackendEvent>), String> {
            let ids = WinFormatIds {
                html: register_clipboard_format(WIN_FMT_HTML)?,
                png: register_clipboard_format(WIN_FMT_PNG)?,
                exclude_monitor: register_clipboard_format(WIN_FMT_EXCLUDE_MONITOR)?,
                can_history: register_clipboard_format(WIN_FMT_CAN_INCLUDE_HISTORY)?,
                can_cloud: register_clipboard_format(WIN_FMT_CAN_UPLOAD_CLOUD)?,
                owner_marker: register_clipboard_format(WIN_FMT_OMNIPUT_OWNER)?,
            };

            let (events_tx, events_rx) = mpsc::channel();
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (startup_tx, startup_rx) = mpsc::channel();

            let handler = Box::new(WinWindowState {
                ids,
                events_tx,
                cmd_rx,
                logger: Arc::clone(&logger),
                active_offer: None,
            });

            let worker_thread = thread::Builder::new()
                .name("omniput-win-clipboard".to_string())
                .spawn(move || {
                    run_clipboard_window_loop(handler, startup_tx);
                })
                .map_err(|e| format!("failed to spawn Windows clipboard thread: {e}"))?;

            let hwnd_raw = startup_rx
                .recv()
                .map_err(|_| "Windows clipboard thread exited during startup".to_string())??;

            logger("clipboard: using Windows message-only clipboard listener (delayed rendering)");

            Ok((
                Self {
                    ids,
                    hwnd_raw,
                    cmd_tx,
                    worker_thread: Some(worker_thread),
                },
                events_rx,
            ))
        }
    }

    impl ClipboardBackend for WindowsClipboardBackend {
        fn read_local_selection(
            &mut self,
            max_bytes: u64,
        ) -> Result<Option<LocalClipboardData>, ReadSelectionError> {
            if get_clipboard_owner() == Some(self.hwnd_raw) {
                return Ok(None);
            }

            // Read raw handles off the window thread and close the clipboard
            // immediately before running UTF-16/CF_HTML/DIB->PNG conversions.
            let raw = match read_clipboard_raw(&self.ids, self.hwnd_raw, max_bytes) {
                Ok(Some(r)) => r,
                Ok(None) => return Ok(None),
                Err(RawReadError::TooLarge { format, size }) => {
                    return Err(ReadSelectionError::TooLarge {
                        format,
                        size,
                        max_bytes,
                    });
                }
                Err(RawReadError::Io(msg)) => return Err(ReadSelectionError::Io(msg)),
            };

            let secret = detect_win_secret(
                raw.has_exclude_monitor,
                raw.can_history.as_deref(),
                raw.can_cloud.as_deref(),
            );
            let mut formats = BTreeMap::new();

            if let Some(utf16) = raw.text_utf16 {
                let text = cf_unicodetext_to_utf8(&utf16, max_bytes)?;
                formats.insert(ClipboardFormat::Text, text);
            }
            if let Some(html_raw) = raw.html {
                let html = cf_html_to_fragment(&html_raw, max_bytes)?;
                formats.insert(ClipboardFormat::Html, html);
            }
            if let Some(png_raw) = raw.png {
                let png = validate_png_bytes(&png_raw, max_bytes)?;
                formats.insert(ClipboardFormat::ImagePng, png);
            } else if let Some(dib_v5) = raw.dib_v5 {
                let png = dib_to_png(&dib_v5, max_bytes)?;
                formats.insert(ClipboardFormat::ImagePng, png);
            } else if let Some(dib) = raw.dib {
                let png = dib_to_png(&dib, max_bytes)?;
                formats.insert(ClipboardFormat::ImagePng, png);
            }

            if formats.is_empty() {
                return Ok(None);
            }
            Ok(Some(LocalClipboardData { formats, secret }))
        }

        fn set_remote_offer(&mut self, offer: OutboundOsOffer) -> Result<(), String> {
            let entries = build_clipboard_entries_for_offer(
                &offer,
                &self.ids,
                std::process::id(),
                MAX_DIB_DECODED_BYTES,
            )?;
            let (reply_tx, reply_rx) = mpsc::channel();
            self.cmd_tx
                .send(WinCmd::SetRemoteOffer {
                    offer,
                    entries,
                    reply: reply_tx,
                })
                .map_err(|_| "Windows clipboard window thread closed".to_string())?;
            post_window_message(self.hwnd_raw, WM_APP_WAKE);
            reply_rx
                .recv()
                .map_err(|_| "Windows clipboard window thread closed".to_string())?
        }

        fn clear_remote_offer(&mut self) -> Result<(), String> {
            let (reply_tx, reply_rx) = mpsc::channel();
            self.cmd_tx
                .send(WinCmd::ClearRemoteOffer { reply: reply_tx })
                .map_err(|_| "Windows clipboard window thread closed".to_string())?;
            post_window_message(self.hwnd_raw, WM_APP_WAKE);
            reply_rx
                .recv()
                .map_err(|_| "Windows clipboard window thread closed".to_string())?
        }
    }

    impl Drop for WindowsClipboardBackend {
        fn drop(&mut self) {
            post_window_message(self.hwnd_raw, WM_APP_SHUTDOWN);
            if let Some(h) = self.worker_thread.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use imp::WindowsClipboardBackend;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use image::Rgba;

    fn test_ids() -> WinFormatIds {
        WinFormatIds {
            html: 0xC001,
            png: 0xC002,
            exclude_monitor: 0xC003,
            can_history: 0xC004,
            can_cloud: 0xC005,
            owner_marker: 0xC006,
        }
    }

    #[test]
    fn cf_unicodetext_round_trips_ascii_and_unicode_and_enforces_limit() {
        let input = "こんにちは omniput 🚀\r\nline2";
        let encoded = utf8_to_cf_unicodetext(input.as_bytes());
        assert!(encoded.ends_with(&[0, 0]));
        let decoded = cf_unicodetext_to_utf8(&encoded, 1024).unwrap();
        assert_eq!(decoded, input.as_bytes());

        // Stops at embedded NUL and tolerates odd trailing byte.
        let mut with_extra = encoded.clone();
        with_extra.extend_from_slice(&[b'X', 0, b'Y']);
        assert_eq!(
            cf_unicodetext_to_utf8(&with_extra, 1024).unwrap(),
            input.as_bytes()
        );

        let err = cf_unicodetext_to_utf8(&encoded, 4).unwrap_err();
        assert!(matches!(err, FormatError::TooLarge { .. }));
    }

    #[test]
    fn cf_html_encodes_exact_byte_offsets_and_round_trips_fragments() {
        let fragment = "<b>Hello 世界</b>";
        let cf_html = fragment_to_cf_html(fragment.as_bytes());
        let text = std::str::from_utf8(cf_html.strip_suffix(&[0u8]).unwrap_or(&cf_html)).unwrap();

        assert!(text.starts_with("Version:0.9\r\nStartHTML:"));
        assert!(text.contains("<!--StartFragment--><b>Hello 世界</b><!--EndFragment-->"));

        // Verify byte offsets in header point to the exact HTML and fragment slices.
        let parse_off = |key: &str| -> usize {
            text.lines()
                .find_map(|l| l.trim_end_matches('\r').strip_prefix(key))
                .unwrap()
                .parse()
                .unwrap()
        };
        let sh = parse_off("StartHTML:");
        let eh = parse_off("EndHTML:");
        let sf = parse_off("StartFragment:");
        let ef = parse_off("EndFragment:");
        assert!(text.as_bytes()[sh..eh].starts_with(b"<html>"));
        assert!(text.as_bytes()[sh..eh].ends_with(b"</html>"));
        assert_eq!(&text.as_bytes()[sf..ef], fragment.as_bytes());

        let decoded = cf_html_to_fragment(&cf_html, 4096).unwrap();
        assert_eq!(decoded, fragment.as_bytes());
    }

    #[test]
    fn cf_html_decodes_full_document_and_fallback_markers() {
        let full_doc = "<html><body><p>Alpha</p></body></html>";
        let cf_html = fragment_to_cf_html(full_doc.as_bytes());
        let decoded = cf_html_to_fragment(&cf_html, 4096).unwrap();
        assert_eq!(decoded, b"<p>Alpha</p>");

        // Missing/invalid numeric offsets fall back to <!--StartFragment--> markers.
        let malformed_header = b"Version:0.9\r\nStartFragment:-1\r\n<html><body><!--StartFragment--><span>Ok</span><!--EndFragment--></body></html>\0";
        let fallback = cf_html_to_fragment(malformed_header, 4096).unwrap();
        assert_eq!(fallback, b"<span>Ok</span>");
    }

    fn decode_png(png_bytes: &[u8]) -> RgbaImage {
        ImageReader::with_format(Cursor::new(png_bytes), ImageFormat::Png)
            .decode()
            .unwrap()
            .to_rgba8()
    }

    #[test]
    fn png_and_dib_round_trip_bottom_up_and_preserve_32bit_alpha() {
        let img = RgbaImage::from_fn(3, 2, |x, y| {
            let alpha = match (x, y) {
                (0, 0) => 0,
                (1, 0) => 128,
                _ => 255,
            };
            Rgba([(x * 80) as u8, (y * 120) as u8, ((x + y) * 50) as u8, alpha])
        });
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();

        let dib = png_to_dib(&png, 1024 * 1024).unwrap();
        // Positive biHeight => bottom-up DIB.
        assert!(read_i32_le(&dib, 8).unwrap() > 0);
        assert_eq!(read_u16_le(&dib, 14).unwrap(), 32);

        let round_tripped_png = dib_to_png(&dib, 1024 * 1024).unwrap();
        let decoded = decode_png(&round_tripped_png);
        assert_eq!(decoded, img);
    }

    #[test]
    fn dib_to_png_handles_top_down_24bit_and_gdi_zero_alpha_and_v5_bitfields() {
        // 1) Top-down 32-bpp BI_RGB where GDI left all alpha bytes 0 -> treated as opaque (255).
        let mut top_down_gdi = vec![0u8; 40 + 2 * 2 * 4];
        top_down_gdi[0..4].copy_from_slice(&40u32.to_le_bytes());
        top_down_gdi[4..8].copy_from_slice(&2i32.to_le_bytes());
        top_down_gdi[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // top-down
        top_down_gdi[12..14].copy_from_slice(&1u16.to_le_bytes());
        top_down_gdi[14..16].copy_from_slice(&32u16.to_le_bytes());
        // Row 0 (top): (R=10,G=20,B=30), (R=40,G=50,B=60) in BGRA with A=0
        top_down_gdi[40..48].copy_from_slice(&[30, 20, 10, 0, 60, 50, 40, 0]);
        // Row 1 (bottom): (R=70,G=80,B=90), (R=100,G=110,B=120)
        top_down_gdi[48..56].copy_from_slice(&[90, 80, 70, 0, 120, 110, 100, 0]);

        let png1 = dib_to_png(&top_down_gdi, 1024 * 1024).unwrap();
        let dec1 = decode_png(&png1);
        assert_eq!(dec1.get_pixel(0, 0), &Rgba([10, 20, 30, 255]));
        assert_eq!(dec1.get_pixel(1, 0), &Rgba([40, 50, 60, 255]));
        assert_eq!(dec1.get_pixel(0, 1), &Rgba([70, 80, 90, 255]));
        assert_eq!(dec1.get_pixel(1, 1), &Rgba([100, 110, 120, 255]));

        // 2) Bottom-up 24-bpp BI_RGB with odd width (stride padded to 4 bytes).
        // Width=1, Height=2 => 3 bytes + 1 padding byte per row.
        let mut bottom_up_24 = vec![0u8; 40 + 2 * 4];
        bottom_up_24[0..4].copy_from_slice(&40u32.to_le_bytes());
        bottom_up_24[4..8].copy_from_slice(&1i32.to_le_bytes());
        bottom_up_24[8..12].copy_from_slice(&2i32.to_le_bytes());
        bottom_up_24[12..14].copy_from_slice(&1u16.to_le_bytes());
        bottom_up_24[14..16].copy_from_slice(&24u16.to_le_bytes());
        // Bottom row (y=1): B=1, G=2, R=3
        bottom_up_24[40..44].copy_from_slice(&[1, 2, 3, 0]);
        // Top row (y=0): B=4, G=5, R=6
        bottom_up_24[44..48].copy_from_slice(&[4, 5, 6, 0]);

        let png2 = dib_to_png(&bottom_up_24, 1024 * 1024).unwrap();
        let dec2 = decode_png(&png2);
        assert_eq!(dec2.get_pixel(0, 0), &Rgba([6, 5, 4, 255]));
        assert_eq!(dec2.get_pixel(0, 1), &Rgba([3, 2, 1, 255]));

        // 3) CF_DIBV5 (124-byte BITMAPV5HEADER) with BI_BITFIELDS and explicit alpha mask.
        let mut dibv5 = vec![0u8; 124 + 4];
        dibv5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5[4..8].copy_from_slice(&1i32.to_le_bytes());
        dibv5[8..12].copy_from_slice(&1i32.to_le_bytes());
        dibv5[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dibv5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dibv5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dibv5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dibv5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
        dibv5[124..128].copy_from_slice(&[11, 22, 33, 44]); // B, G, R, A

        let png3 = dib_to_png(&dibv5, 1024 * 1024).unwrap();
        let dec3 = decode_png(&png3);
        assert_eq!(dec3.get_pixel(0, 0), &Rgba([33, 22, 11, 44]));

        // 4) Rejects decoded dimensions exceeding max_bytes before pixel allocation.
        let mut huge_hdr = vec![0u8; 40];
        huge_hdr[0..4].copy_from_slice(&40u32.to_le_bytes());
        huge_hdr[4..8].copy_from_slice(&1000i32.to_le_bytes());
        huge_hdr[8..12].copy_from_slice(&1000i32.to_le_bytes());
        huge_hdr[12..14].copy_from_slice(&1u16.to_le_bytes());
        huge_hdr[14..16].copy_from_slice(&32u16.to_le_bytes());
        let err = dib_to_png(&huge_hdr, 4096).unwrap_err();
        assert!(matches!(err, FormatError::DecodedTooLarge { .. }));
    }

    #[test]
    fn format_mapping_and_secret_marker_detection_and_application() {
        let ids = test_ids();
        assert_eq!(
            map_win_format_id(CF_UNICODETEXT, &ids),
            Some((ClipboardFormat::Text, WinNativeFormat::UnicodeText))
        );
        assert_eq!(
            map_win_format_id(ids.html, &ids),
            Some((ClipboardFormat::Html, WinNativeFormat::Html))
        );
        assert_eq!(
            map_win_format_id(ids.png, &ids),
            Some((ClipboardFormat::ImagePng, WinNativeFormat::Png))
        );
        assert_eq!(
            map_win_format_id(CF_DIB, &ids),
            Some((ClipboardFormat::ImagePng, WinNativeFormat::Dib))
        );
        assert_eq!(map_win_format_id(99999, &ids), None);

        // Secret detection logic
        assert!(!detect_win_secret(false, None, None));
        assert!(!detect_win_secret(
            false,
            Some(&1u32.to_le_bytes()),
            Some(&1u32.to_le_bytes())
        ));
        assert!(detect_win_secret(true, None, None));
        assert!(detect_win_secret(false, Some(&WIN_SECRET_DWORD_ZERO), None));
        assert!(detect_win_secret(false, None, Some(&WIN_SECRET_DWORD_ZERO)));

        // Secret application + mixed inline/delayed offer entries
        let mut inline = BTreeMap::new();
        inline.insert(ClipboardFormat::Text, b"pw123".to_vec());
        let offer = OutboundOsOffer {
            offer_id: 42,
            formats: vec![
                (ClipboardFormat::Text, 5),
                (ClipboardFormat::ImagePng, 200_000),
            ],
            secret: true,
            inline_payloads: inline,
        };

        let entries =
            build_clipboard_entries_for_offer(&offer, &ids, 1234, MAX_DIB_DECODED_BYTES).unwrap();

        // Owner marker + 3 secret markers + eager CF_UNICODETEXT + delayed PNG + delayed CF_DIB
        assert!(entries.iter().any(|(id, p)| {
            *id == ids.owner_marker && p.as_deref() == Some(&1234u32.to_le_bytes())
        }));
        assert!(entries.iter().any(|(id, p)| {
            *id == ids.exclude_monitor && p.as_deref() == Some(&WIN_SECRET_DWORD_ZERO)
        }));
        assert!(entries.iter().any(|(id, p)| {
            *id == ids.can_history && p.as_deref() == Some(&WIN_SECRET_DWORD_ZERO)
        }));
        assert!(entries.iter().any(|(id, p)| {
            *id == ids.can_cloud && p.as_deref() == Some(&WIN_SECRET_DWORD_ZERO)
        }));
        assert!(entries.iter().any(|(id, p)| {
            *id == CF_UNICODETEXT
                && p.as_deref() == Some(utf8_to_cf_unicodetext(b"pw123").as_slice())
        }));
        assert!(entries.iter().any(|(id, p)| *id == ids.png && p.is_none()));
        assert!(entries.iter().any(|(id, p)| *id == CF_DIB && p.is_none()));
    }

    #[test]
    fn delayed_render_bound_handles_success_refusal_and_timeout_with_fake_engine() {
        let (events_tx, events_rx) = mpsc::channel();

        // 1) Timeout when fake engine does not respond within bound
        let err = render_format_with_deadline(
            7,
            ClipboardFormat::ImagePng,
            None,
            None,
            &events_tx,
            Duration::from_millis(25),
        )
        .unwrap_err();
        assert_eq!(err, FetchFailure::TimedOut);
        assert!(matches!(
            events_rx.recv().unwrap(),
            BackendEvent::FetchFormat {
                offer_id: 7,
                format: ClipboardFormat::ImagePng,
                ..
            }
        ));

        // 2) Success when fake engine replies promptly
        let responder = std::thread::spawn(move || {
            if let Ok(BackendEvent::FetchFormat { reply, .. }) = events_rx.recv() {
                let _ = reply.send(Ok(b"fetched-png".to_vec()));
            }
            if let Ok(BackendEvent::FetchFormat { reply, .. }) = events_rx.recv() {
                let _ = reply.send(Err(FetchFailure::Gone));
            }
        });

        let ok = render_format_with_deadline(
            8,
            ClipboardFormat::ImagePng,
            None,
            None,
            &events_tx,
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(ok, b"fetched-png");

        // 3) Propagates typed refusal from engine
        let refused = render_format_with_deadline(
            8,
            ClipboardFormat::Html,
            None,
            None,
            &events_tx,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(refused, FetchFailure::Gone);

        responder.join().unwrap();
    }
}
