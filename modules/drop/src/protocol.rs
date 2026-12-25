//! Wire format exchanged between `omniput-drop` peers over `omniput-module-sdk`.
//!
//! A file travels as one blob that carries its own name, so there is nothing to
//! match up on arrival. The answer comes back as a small message.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use omniput_module_sdk::MAX_BLOB_BYTES;
use serde::{Deserialize, Serialize};

/// Room for the header in a blob.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Largest file that fits a blob together with its header.
pub const MAX_FILE_BYTES: usize = MAX_BLOB_BYTES - MAX_HEADER_BYTES;
const LENGTH_BYTES: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHeader {
    /// Chosen by the sender. The SDK's transfer IDs would not do: each PC
    /// numbers its transfers for itself.
    pub file_id: u64,
    pub file_name: String,
    pub is_image: bool,
}

/// An ID no other file of this PC has, not even one sent before a restart.
pub fn new_file_id() -> u64 {
    static NEXT: OnceLock<AtomicU64> = OnceLock::new();
    NEXT.get_or_init(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        AtomicU64::new(now.map_or(1, |t| t.as_micros() as u64))
    })
    .fetch_add(1, Ordering::Relaxed)
}

/// The blob for a file, or `None` if its name is absurdly long.
pub fn encode_file(header: &FileHeader, data: &[u8]) -> Option<Vec<u8>> {
    let header = serde_json::to_vec(header).ok()?;
    if LENGTH_BYTES + header.len() > MAX_HEADER_BYTES {
        return None;
    }
    let mut blob = Vec::with_capacity(LENGTH_BYTES + header.len() + data.len());
    blob.extend((header.len() as u32).to_le_bytes());
    blob.extend(header);
    blob.extend(data);
    Some(blob)
}

/// The file in a blob, or `None` if it does not hold one.
pub fn decode_file(blob: &[u8]) -> Option<(FileHeader, &[u8])> {
    let (length, rest) = blob.split_first_chunk::<LENGTH_BYTES>()?;
    let length = u32::from_le_bytes(*length) as usize;
    if length > MAX_HEADER_BYTES {
        return None;
    }
    let (header, data) = rest.split_at_checked(length)?;
    Some((serde_json::from_slice(header).ok()?, data))
}

/// What the receiver answers, over `ModuleClient::send_message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileReply {
    /// The file is safely on disk.
    Saved {
        file_id: u64,
    },
    Failed {
        file_id: u64,
        reason: String,
    },
}

impl FileReply {
    pub fn encode(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_arrives_with_its_own_name() {
        let header = FileHeader {
            file_id: new_file_id(),
            file_name: "スケッチ.png".to_string(),
            is_image: true,
        };
        for data in [&b""[..], b"pixels"] {
            let blob = encode_file(&header, data).unwrap();
            assert_eq!(decode_file(&blob), Some((header.clone(), data)));
        }
        assert_ne!(new_file_id(), new_file_id());
    }

    #[test]
    fn what_is_not_a_file_is_refused() {
        let header = FileHeader {
            file_id: 1,
            file_name: "a".into(),
            is_image: false,
        };
        let blob = encode_file(&header, b"").unwrap();
        for end in 0..blob.len() {
            assert_eq!(decode_file(&blob[..end]), None);
        }
        assert_eq!(decode_file(&[0xff; 64]), None);
        let long = FileHeader {
            file_name: "x".repeat(MAX_HEADER_BYTES),
            ..header
        };
        assert_eq!(encode_file(&long, b""), None);
    }

    #[test]
    fn replies_round_trip() {
        let reply = FileReply::Failed {
            file_id: 42,
            reason: "disk full".into(),
        };
        assert_eq!(FileReply::decode(&reply.encode().unwrap()).unwrap(), reply);
    }
}
