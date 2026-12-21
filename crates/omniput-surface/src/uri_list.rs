//! Parser for RFC 2483 `text/uri-list` payloads delivered by Wayland / desktop
//! drag-and-drop offers.

use std::path::PathBuf;

/// Parses a `text/uri-list` payload into local filesystem paths.
///
/// Skips blank lines and `#` comment lines, strips `file://` (and
/// `file://localhost`) prefixes, and percent-decodes UTF-8 byte sequences.
pub fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("file://") else {
            continue;
        };
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode(path_part);
        if !decoded.is_empty() {
            paths.push(PathBuf::from(decoded));
        }
    }
    paths
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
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

    #[test]
    fn parse_uri_list_decodes_spaces_and_skips_comments() {
        let raw = "# comment\r\nfile:///tmp/my%20photo.png\r\nfile://localhost/tmp/a%2Bb.jpg\nhttp://ignored.example/x\n";
        let paths = parse_uri_list(raw);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/my photo.png"),
                PathBuf::from("/tmp/a+b.jpg"),
            ]
        );
    }
}
