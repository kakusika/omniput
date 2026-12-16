//! Wire protocol exchanged between `omniput-drop` peers over `omniput-module-sdk`
//! reliable small messages (`send_message`), paired with `send_blob` payloads.

use serde::{Deserialize, Serialize};

/// Control message carried over `ModuleClient::send_message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DropWireMessage {
    /// Metadata accompanying a `send_blob` transfer with the matching `transfer_id`.
    Header {
        transfer_id: u64,
        file_name: String,
        size_bytes: u64,
        is_image: bool,
    },
    /// Confirmation sent back to the sender once the file is safely saved to disk.
    Saved {
        transfer_id: u64,
        saved_name: String,
    },
    /// Error report sent back to the sender if saving failed on the receiver.
    Failed {
        transfer_id: u64,
        reason: String,
    },
}

impl DropWireMessage {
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
    fn wire_messages_round_trip() {
        let msg = DropWireMessage::Header {
            transfer_id: 42,
            file_name: "sketch.png".to_string(),
            size_bytes: 123_456,
            is_image: true,
        };
        let encoded = msg.encode().expect("encode");
        let decoded = DropWireMessage::decode(&encoded).expect("decode");
        assert_eq!(decoded, msg);
    }
}
