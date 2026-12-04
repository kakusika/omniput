//! Persistent trust store backed by cotomet (`.ctmt`) via `omniput-config`.
//!
//! Stores the local Curve25519 static keypair and trusted remote peers in the
//! OS-appropriate per-user data location (`directories::ProjectDirs::data_local_dir()`).
//! The key and the trusted peers must survive reboots, so they are data, not
//! state (some systems clear `$XDG_STATE_HOME` at boot):
//! - Linux / Unix: `$XDG_DATA_HOME/omniput/trust.ctmt` (default `~/.local/share/omniput/trust.ctmt`)
//! - Windows: `%LOCALAPPDATA%\omniput\data\trust.ctmt` (local, not roaming, for
//!   secret key material)
//!
//! Writes are atomic (`tmp` file in the same directory + `0o600` mode on Unix
//! before writing key bytes + `fsync` + `rename`) so a crash never truncates
//! the trust store or exposes the private key.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use omniput_config::{
    GroupInfo, LocalIdentityData, TRUST_STORE_VERSION, TrustMode, TrustScope, TrustStoreData,
    TrustedPeerRecord, parse_trust_store, render_trust_store,
};

use crate::pairing::{Fingerprint, decode_hex_array, encode_hex, fingerprint_from_pubkey};
use crate::{NOISE_XX_PATTERN, NetError};

const TRUST_FILE_NAME: &str = "trust.ctmt";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns the OS-appropriate per-user path for `trust.ctmt`.
pub fn default_trust_store_path() -> Result<PathBuf, NetError> {
    let proj = ProjectDirs::from("", "", "omniput").ok_or_else(|| {
        NetError::Trust("could not determine per-user data directory".to_string())
    })?;
    let dir = proj.data_local_dir();
    Ok(dir.join(TRUST_FILE_NAME))
}

/// In-memory representation of a trusted remote peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub public_key: [u8; 32],
    pub trust_scope: TrustScope,
    pub introduced_by: Option<Fingerprint>,
    pub added_at_unix_secs: u64,
    pub last_addr: Option<SocketAddr>,
}

/// Local static identity and trusted peer database.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
    device_name: String,
    local_private_key: [u8; 32],
    local_public_key: [u8; 32],
    local_fingerprint: Fingerprint,
    trust_mode: TrustMode,
    group: Option<GroupInfo>,
    peers: HashMap<Fingerprint, TrustedPeer>,
}

impl TrustStore {
    /// Loads the trust store from `path`, or generates a new static Curve25519
    /// keypair and atomically writes a fresh trust store if `path` does not exist.
    pub fn load_or_create(path: PathBuf, default_device_name: &str) -> Result<Self, NetError> {
        if path.exists() {
            Self::load(path)
        } else {
            let store = Self::generate(path, default_device_name)?;
            store.save_atomic()?;
            Ok(store)
        }
    }

    /// Generates a fresh [`TrustStore`] with a new random Curve25519 static
    /// keypair without reading from `path` (still writes to `path` on save).
    pub fn generate(path: PathBuf, device_name: &str) -> Result<Self, NetError> {
        if device_name.trim().is_empty() {
            return Err(NetError::Trust("device_name must not be empty".to_string()));
        }
        let params: snow::params::NoiseParams = NOISE_XX_PATTERN.parse()?;
        let kp = snow::Builder::new(params).generate_keypair()?;
        let local_private_key: [u8; 32] = kp
            .private
            .try_into()
            .map_err(|_| NetError::Trust("unexpected private key length".to_string()))?;
        let local_public_key: [u8; 32] = kp
            .public
            .try_into()
            .map_err(|_| NetError::Trust("unexpected public key length".to_string()))?;
        let local_fingerprint = fingerprint_from_pubkey(&local_public_key);

        Ok(Self {
            path,
            device_name: device_name.to_string(),
            local_private_key,
            local_public_key,
            local_fingerprint,
            trust_mode: TrustMode::Pairwise,
            group: None,
            peers: HashMap::new(),
        })
    }

    /// Loads and validates an existing trust store from `path`.
    pub fn load(path: PathBuf) -> Result<Self, NetError> {
        let src = fs::read_to_string(&path)?;
        let data = parse_trust_store(Some(&path), &src)?;
        Self::from_data(path, data)
    }

    /// Renders an encoded snapshot of the trust store so disk I/O can run without holding locks.
    pub(crate) fn prepare_atomic_save(&self) -> Result<(PathBuf, Vec<u8>), NetError> {
        let data = self.to_data();
        let rendered = render_trust_store(&data)?;
        Ok((self.path.clone(), rendered.into_bytes()))
    }

    /// Atomically persists the trust store to disk using cotomet formatting.
    pub fn save_atomic(&self) -> Result<(), NetError> {
        let (path, bytes) = self.prepare_atomic_save()?;
        atomic_write_restricted(&path, &bytes)
    }

    /// Path to the persisted `.ctmt` file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Local device display name.
    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Local Curve25519 static private key (32 bytes).
    #[must_use]
    pub fn local_private_key(&self) -> &[u8; 32] {
        &self.local_private_key
    }

    /// Local Curve25519 static public key (32 bytes).
    #[must_use]
    pub fn local_public_key(&self) -> &[u8; 32] {
        &self.local_public_key
    }

    /// Fingerprint of the local static public key.
    #[must_use]
    pub const fn local_fingerprint(&self) -> Fingerprint {
        self.local_fingerprint
    }

    /// Current trust evaluation mode (`Pairwise` or `Group`).
    #[must_use]
    pub const fn trust_mode(&self) -> TrustMode {
        self.trust_mode
    }

    /// Group identity when operating in [`TrustMode::Group`].
    #[must_use]
    pub const fn group(&self) -> Option<&GroupInfo> {
        self.group.as_ref()
    }

    /// Updates the trust mode and group metadata.
    pub fn set_group(&mut self, mode: TrustMode, group: Option<GroupInfo>) {
        self.trust_mode = mode;
        self.group = group;
    }

    /// Looks up a trusted peer by [`Fingerprint`].
    #[must_use]
    pub fn get_peer(&self, fp: &Fingerprint) -> Option<&TrustedPeer> {
        self.peers.get(fp)
    }

    /// Looks up a trusted peer by exact 32-byte static public key.
    #[must_use]
    pub fn find_by_public_key(&self, public_key: &[u8; 32]) -> Option<&TrustedPeer> {
        let fp = fingerprint_from_pubkey(public_key);
        self.peers
            .get(&fp)
            .filter(|peer| &peer.public_key == public_key)
    }

    /// Returns a snapshot vector of all trusted peers.
    #[must_use]
    pub fn peers(&self) -> Vec<TrustedPeer> {
        let mut list: Vec<TrustedPeer> = self.peers.values().cloned().collect();
        list.sort_by_key(|p| p.fingerprint);
        list
    }

    /// Inserts or updates a directly paired peer and returns its record.
    pub fn insert_direct_peer(
        &mut self,
        name: String,
        public_key: [u8; 32],
        last_addr: Option<SocketAddr>,
    ) -> TrustedPeer {
        let fingerprint = fingerprint_from_pubkey(&public_key);
        let added_at_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let peer = TrustedPeer {
            fingerprint,
            name,
            public_key,
            trust_scope: TrustScope::Direct,
            introduced_by: None,
            added_at_unix_secs,
            last_addr,
        };
        self.peers.insert(fingerprint, peer.clone());
        peer
    }

    /// Inserts or updates a trusted peer with explicit scope and introducer,
    /// preserving `added_at_unix_secs` and existing `last_addr` when omitted.
    pub fn upsert_peer(
        &mut self,
        name: String,
        public_key: [u8; 32],
        trust_scope: TrustScope,
        introduced_by: Option<Fingerprint>,
        last_addr: Option<SocketAddr>,
    ) -> TrustedPeer {
        let fingerprint = fingerprint_from_pubkey(&public_key);
        let existing = self.peers.get(&fingerprint);
        let added_at_unix_secs = existing.map_or_else(
            || {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            },
            |p| p.added_at_unix_secs,
        );
        let merged_addr = last_addr.or_else(|| existing.and_then(|p| p.last_addr));
        let peer = TrustedPeer {
            fingerprint,
            name,
            public_key,
            trust_scope,
            introduced_by,
            added_at_unix_secs,
            last_addr: merged_addr,
        };
        self.peers.insert(fingerprint, peer.clone());
        peer
    }

    /// Updates a peer's last known socket address if present.
    pub fn update_peer_addr(&mut self, fp: &Fingerprint, addr: SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(fp) {
            peer.last_addr = Some(addr);
            true
        } else {
            false
        }
    }

    /// Removes a trusted peer by fingerprint.
    pub fn remove_peer(&mut self, fp: &Fingerprint) -> Option<TrustedPeer> {
        self.peers.remove(fp)
    }

    /// Removes all trusted peers from the local store.
    pub fn clear_peers(&mut self) {
        self.peers.clear();
    }

    fn from_data(path: PathBuf, data: TrustStoreData) -> Result<Self, NetError> {
        let local_private_key = decode_hex_array::<32>(&data.local_identity.private_key_hex)
            .ok_or_else(|| NetError::Trust("invalid local private key hex".to_string()))?;
        let local_public_key = decode_hex_array::<32>(&data.local_identity.public_key_hex)
            .ok_or_else(|| NetError::Trust("invalid local public key hex".to_string()))?;
        let local_fingerprint = fingerprint_from_pubkey(&local_public_key);

        let mut peers = HashMap::with_capacity(data.peers.len());
        for rec in data.peers {
            let public_key = decode_hex_array::<32>(&rec.public_key_hex)
                .ok_or_else(|| NetError::Trust(format!("invalid public key for {}", rec.name)))?;
            let expected_fp = fingerprint_from_pubkey(&public_key);
            let parsed_fp = Fingerprint::from_hex(&rec.fingerprint)
                .map_err(|_| NetError::Trust(format!("invalid fingerprint for {}", rec.name)))?;
            if parsed_fp != expected_fp {
                return Err(NetError::Trust(format!(
                    "fingerprint mismatch for peer `{}`",
                    rec.name
                )));
            }
            let introduced_by = rec
                .introduced_by
                .as_deref()
                .map(Fingerprint::from_hex)
                .transpose()
                .map_err(|_| {
                    NetError::Trust(format!(
                        "invalid introduced_by fingerprint for {}",
                        rec.name
                    ))
                })?;
            let last_addr = rec
                .last_addr
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|err| {
                    NetError::Trust(format!("invalid last_addr for {}: {err}", rec.name))
                })?;

            peers.insert(
                parsed_fp,
                TrustedPeer {
                    fingerprint: parsed_fp,
                    name: rec.name,
                    public_key,
                    trust_scope: rec.trust_scope,
                    introduced_by,
                    added_at_unix_secs: rec.added_at_unix_secs,
                    last_addr,
                },
            );
        }

        Ok(Self {
            path,
            device_name: data.local_identity.device_name,
            local_private_key,
            local_public_key,
            local_fingerprint,
            trust_mode: data.trust_mode,
            group: data.group,
            peers,
        })
    }

    fn to_data(&self) -> TrustStoreData {
        let mut peer_list: Vec<&TrustedPeer> = self.peers.values().collect();
        peer_list.sort_by_key(|p| p.fingerprint);

        TrustStoreData {
            version: TRUST_STORE_VERSION,
            trust_mode: self.trust_mode,
            group: self.group.clone(),
            local_identity: LocalIdentityData {
                device_name: self.device_name.clone(),
                private_key_hex: encode_hex(&self.local_private_key),
                public_key_hex: encode_hex(&self.local_public_key),
            },
            peers: peer_list
                .into_iter()
                .map(|p| TrustedPeerRecord {
                    fingerprint: p.fingerprint.to_hex(),
                    name: p.name.clone(),
                    public_key_hex: encode_hex(&p.public_key),
                    trust_scope: p.trust_scope,
                    introduced_by: p.introduced_by.map(Fingerprint::to_hex),
                    added_at_unix_secs: p.added_at_unix_secs,
                    last_addr: p.last_addr.map(|a| a.to_string()),
                })
                .collect(),
        }
    }
}

pub(crate) fn atomic_write_restricted(path: &Path, bytes: &[u8]) -> Result<(), NetError> {
    let parent = path.parent().ok_or_else(|| {
        NetError::Trust(format!(
            "trust store path `{}` has no parent",
            path.display()
        ))
    })?;
    ensure_private_dir(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(TRUST_FILE_NAME);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), NetError> {
    if dir.exists() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "omniput-net-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn trust_store_round_trip_and_atomic_write() {
        let tmp = TempDir::new("trust");
        let path = tmp.0.join("nested").join("trust.ctmt");

        let mut store = TrustStore::load_or_create(path.clone(), "workstation").unwrap();
        let peer_pk = [0x7Au8; 32];
        let peer = store.insert_direct_peer(
            "laptop".to_string(),
            peer_pk,
            Some("127.0.0.1:24950".parse().unwrap()),
        );
        store.save_atomic().unwrap();

        // No leftover temp files in directory
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["trust.ctmt".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = TrustStore::load_or_create(path, "ignored").unwrap();
        assert_eq!(reloaded.local_public_key(), store.local_public_key());
        assert_eq!(reloaded.local_private_key(), store.local_private_key());
        assert_eq!(reloaded.local_fingerprint(), store.local_fingerprint());
        assert_eq!(reloaded.find_by_public_key(&peer_pk), Some(&peer));
    }
}
