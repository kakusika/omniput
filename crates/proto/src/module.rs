//! Shared module-channel constants and module name validation.

use thiserror::Error;

/// Maximum length in bytes/chars of a valid module name.
pub const MAX_MODULE_NAME_LEN: usize = 32;

/// Maximum payload size in bytes for a single reliable small module message
/// (`4 KiB`). Payloads larger than this must use blob transfers.
pub const MAX_MODULE_MESSAGE_BYTES: usize = 4096;

/// Core-wide maximum payload size in bytes for a single blob transfer
/// (`64 MiB`). Feature modules may enforce lower limits (for example,
/// clipboard's `32 MiB` default).
pub const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;

/// Transport chunk payload size in bytes for blob transfers (`1024` bytes),
/// chosen so outer header + protobuf + chunk + Noise AEAD tag fit comfortably
/// inside a 1280-byte IPv6/tunnel path MTU without IP fragmentation.
pub const BLOB_CHUNK_BYTES: usize = 1024;

/// Local IPC chunk size in bytes for streaming blobs between core and a
/// registered module (`256 KiB`), well below `MAX_IPC_FRAME_BYTES` (`1 MiB`).
pub const IPC_BLOB_CHUNK_BYTES: usize = 256 * 1024;

/// Error returned when validating a module name.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModuleNameError {
    #[error("module name must not be empty")]
    Empty,
    #[error("module name `{name}` exceeds maximum length of {MAX_MODULE_NAME_LEN} characters")]
    TooLong { name: String },
    #[error(
        "module name `{name}` contains invalid characters (allowed: lowercase ASCII letters, digits, and `-`)"
    )]
    InvalidCharacters { name: String },
}

/// Validates a module name (`1..=32` characters, lowercase ASCII `a-z`, `0-9`,
/// and `-` only).
pub fn validate_module_name(name: &str) -> Result<(), ModuleNameError> {
    if name.is_empty() {
        return Err(ModuleNameError::Empty);
    }
    if name.len() > MAX_MODULE_NAME_LEN {
        return Err(ModuleNameError::TooLong {
            name: name.to_string(),
        });
    }
    if !name
        .bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(ModuleNameError::InvalidCharacters {
            name: name.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_module_names() {
        assert!(validate_module_name("clipboard").is_ok());
        assert!(validate_module_name("echo-module-1").is_ok());
        assert!(validate_module_name("a").is_ok());
        assert!(validate_module_name(&"a".repeat(32)).is_ok());

        assert!(matches!(
            validate_module_name(""),
            Err(ModuleNameError::Empty)
        ));
        assert!(matches!(
            validate_module_name(&"a".repeat(33)),
            Err(ModuleNameError::TooLong { .. })
        ));
        for bad in ["Clipboard", "echo_mod", "echo.mod", "echo mod", "日本語"] {
            assert!(
                matches!(
                    validate_module_name(bad),
                    Err(ModuleNameError::InvalidCharacters { .. })
                ),
                "expected invalid for `{bad}`"
            );
        }
    }
}
