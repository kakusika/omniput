//! Cotomet-backed trust store schema and validation.
//!
//! Uses `serde_cotomet` directly (no `Value::Call` nodes) so the local
//! identity keypair, trusted peers, and future group-trust metadata round-trip
//! cleanly through `cotomet::parse_file` / `cotomet::from_value` /
//! `cotomet::to_string`.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// Current trust-store schema version.
pub const TRUST_STORE_VERSION: u32 = 1;

/// Trust evaluation policy for the local node.
///
/// P5 implements [`TrustMode::Pairwise`]; [`TrustMode::Group`] is modeled in
/// the schema so P6 config sync can propagate group membership without
/// migrating the on-disk format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustMode {
    #[default]
    Pairwise,
    Group,
}

/// How a trusted peer entered the local trust store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustScope {
    /// Confirmed directly via Noise XX 6-digit code comparison.
    #[default]
    Direct,
    /// Propagated through a trusted group peer (reserved for P6).
    Group,
}

/// Group metadata reserved for P6 group trust propagation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    pub id: String,
    pub name: String,
}

/// Local node's Curve25519 static identity keypair and display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalIdentityData {
    pub device_name: String,
    pub private_key_hex: String,
    pub public_key_hex: String,
}

/// A single trusted remote peer entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeerRecord {
    pub fingerprint: String,
    pub name: String,
    pub public_key_hex: String,
    pub trust_scope: TrustScope,
    /// Fingerprint of the peer that vouched for this peer when
    /// `trust_scope == TrustScope::Group` (unused / `None` in P5).
    pub introduced_by: Option<String>,
    pub added_at_unix_secs: u64,
    pub last_addr: Option<String>,
}

/// Persisted trust store document serialized as `.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustStoreData {
    pub version: u32,
    pub trust_mode: TrustMode,
    pub group: Option<GroupInfo>,
    pub local_identity: LocalIdentityData,
    pub peers: Vec<TrustedPeerRecord>,
}

/// Parses and validates a `.ctmt` trust store document.
pub fn parse_trust_store(file: Option<&Path>, src: &str) -> Result<TrustStoreData, ConfigError> {
    let parsed = cotomet::parse_file(src).map_err(|err| ConfigError::Syntax {
        file: file.map(Path::to_path_buf),
        line: err.line,
        column: err.column,
        offset: err.offset,
        message: err.message,
    })?;

    let data: TrustStoreData = cotomet::from_value(parsed.body).map_err(|err| match err {
        cotomet::SerdeError::Syntax(syn) => ConfigError::Syntax {
            file: file.map(Path::to_path_buf),
            line: syn.line,
            column: syn.column,
            offset: syn.offset,
            message: syn.message,
        },
        cotomet::SerdeError::Data { message, path } => {
            let full_display = cotomet::SerdeError::Data {
                message: message.clone(),
                path: path.clone(),
            }
            .to_string();
            let key_path = if path.is_empty() {
                None
            } else {
                full_display
                    .strip_suffix(&format!(": {message}"))
                    .map(str::to_string)
            };
            ConfigError::Data {
                file: file.map(Path::to_path_buf),
                key_path,
                message,
            }
        }
    })?;

    validate_trust_store(file, &data)?;
    Ok(data)
}

/// Validates semantic invariants on a [`TrustStoreData`] and renders it to `.ctmt`.
pub fn render_trust_store(data: &TrustStoreData) -> Result<String, ConfigError> {
    validate_trust_store(None, data)?;
    let mut rendered = cotomet::to_string(data).map_err(|err| ConfigError::Data {
        file: None,
        key_path: None,
        message: err.to_string(),
    })?;
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

fn validate_trust_store(file: Option<&Path>, data: &TrustStoreData) -> Result<(), ConfigError> {
    let err = |field: &str, msg: String| ConfigError::Validation {
        file: file.map(Path::to_path_buf),
        rule: field.to_string(),
        message: msg,
    };

    if data.version != TRUST_STORE_VERSION {
        return Err(err(
            "version",
            format!(
                "unsupported trust store version {} (expected {TRUST_STORE_VERSION})",
                data.version
            ),
        ));
    }
    if data.local_identity.device_name.trim().is_empty() {
        return Err(err(
            "local_identity.device_name",
            "device_name must not be empty".to_string(),
        ));
    }
    if !is_valid_hex(&data.local_identity.private_key_hex, 64) {
        return Err(err(
            "local_identity.private_key_hex",
            "private_key_hex must be 64 hexadecimal characters".to_string(),
        ));
    }
    if !is_valid_hex(&data.local_identity.public_key_hex, 64) {
        return Err(err(
            "local_identity.public_key_hex",
            "public_key_hex must be 64 hexadecimal characters".to_string(),
        ));
    }

    let mut seen_fp = HashSet::new();
    let mut seen_pk = HashSet::new();
    for peer in &data.peers {
        if !is_valid_hex(&peer.fingerprint, 32) {
            return Err(err(
                "peers.fingerprint",
                format!("peer `{}` fingerprint must be 32 hex chars", peer.name),
            ));
        }
        if !is_valid_hex(&peer.public_key_hex, 64) {
            return Err(err(
                "peers.public_key_hex",
                format!("peer `{}` public_key_hex must be 64 hex chars", peer.name),
            ));
        }
        if peer.name.trim().is_empty() {
            return Err(err("peers.name", "peer name must not be empty".to_string()));
        }
        if !seen_fp.insert(peer.fingerprint.as_str()) {
            return Err(err(
                "peers.fingerprint",
                format!("duplicate peer fingerprint `{}`", peer.fingerprint),
            ));
        }
        if !seen_pk.insert(peer.public_key_hex.as_str()) {
            return Err(err(
                "peers.public_key_hex",
                format!("duplicate peer public key for `{}`", peer.name),
            ));
        }
    }

    Ok(())
}

fn is_valid_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_identity() -> LocalIdentityData {
        LocalIdentityData {
            device_name: "laptop".to_string(),
            private_key_hex: "11".repeat(32),
            public_key_hex: "22".repeat(32),
        }
    }

    #[test]
    fn empty_peers_round_trips_through_cotomet() {
        let store = TrustStoreData {
            version: TRUST_STORE_VERSION,
            trust_mode: TrustMode::Pairwise,
            group: None,
            local_identity: sample_identity(),
            peers: Vec::new(),
        };
        let rendered = render_trust_store(&store).unwrap();
        let parsed = parse_trust_store(None, &rendered).unwrap();
        assert_eq!(parsed, store);
    }

    #[test]
    fn multiple_peers_and_group_metadata_round_trip() {
        let store = TrustStoreData {
            version: TRUST_STORE_VERSION,
            trust_mode: TrustMode::Group,
            group: Some(GroupInfo {
                id: "grp-1".to_string(),
                name: "desk".to_string(),
            }),
            local_identity: sample_identity(),
            peers: vec![
                TrustedPeerRecord {
                    fingerprint: "aa".repeat(16),
                    name: "desktop".to_string(),
                    public_key_hex: "33".repeat(32),
                    trust_scope: TrustScope::Direct,
                    introduced_by: None,
                    added_at_unix_secs: 1_700_000_000,
                    last_addr: Some("192.168.1.10:24950".to_string()),
                },
                TrustedPeerRecord {
                    fingerprint: "bb".repeat(16),
                    name: "winbox".to_string(),
                    public_key_hex: "44".repeat(32),
                    trust_scope: TrustScope::Group,
                    introduced_by: Some("aa".repeat(16)),
                    added_at_unix_secs: 1_700_000_123,
                    last_addr: None,
                },
            ],
        };
        let rendered = render_trust_store(&store).unwrap();
        let parsed = parse_trust_store(None, &rendered).unwrap();
        assert_eq!(parsed, store);
    }

    #[test]
    fn rejects_invalid_key_length_and_duplicate_peer() {
        let mut store = TrustStoreData {
            version: TRUST_STORE_VERSION,
            trust_mode: TrustMode::Pairwise,
            group: None,
            local_identity: sample_identity(),
            peers: vec![TrustedPeerRecord {
                fingerprint: "aa".repeat(16),
                name: "a".to_string(),
                public_key_hex: "33".repeat(32),
                trust_scope: TrustScope::Direct,
                introduced_by: None,
                added_at_unix_secs: 1,
                last_addr: None,
            }],
        };
        store.peers.push(store.peers[0].clone());
        assert!(render_trust_store(&store).is_err());

        store.peers.truncate(1);
        store.local_identity.private_key_hex = "abcd".to_string();
        assert!(render_trust_store(&store).is_err());
    }
}
