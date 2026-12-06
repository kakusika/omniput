//! Pairing helpers: public-key fingerprints, handshake-bound 6-digit code
//! derivation, and the time-limited pairing window.
//!
//! # 6-Digit Code Derivation
//!
//! Both peers derive the verification code from the Noise XX `handshake_hash`
//! (`32` bytes from BLAKE2s) via domain-separated BLAKE2s rejection sampling:
//!
//! 1. Compute `digest = BLAKE2s("omniput-pair-code-v1" || handshake_hash || counter_le)`
//!    for `counter = 0, 1, ...`.
//! 2. Read consecutive 4-byte little-endian `u32` words from `digest`.
//! 3. Accept the first word `x < 4_294_000_000` (`(2^32 / 1_000_000) * 1_000_000`)
//!    and return `format!("{:06}", x % 1_000_000)`.
//!
//! Because `4_294_000_000` is an exact multiple of `1_000_000`, every 6-digit
//! code in `000000..=999999` has exact uniform probability `10^-6` (zero modulo
//! bias), and any MITM modifying ephemeral or static keys changes
//! `handshake_hash` and therefore changes the code on at least one peer.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::clock::BootTime;

use blake2::{Blake2s256, Digest};

const FP_DOMAIN: &[u8] = b"omniput-pk-fp-v1";
const CODE_DOMAIN: &[u8] = b"omniput-pair-code-v1";
const GROUP_ID_DOMAIN: &[u8] = b"omniput-group-id-v1";
const REJECTION_LIMIT: u32 = 4_294_000_000;

/// 128-bit BLAKE2s public-key fingerprint uniquely identifying a peer key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint([u8; 16]);

impl Fingerprint {
    /// Wraps raw 16-byte fingerprint material.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Returns the raw 16-byte fingerprint.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Encodes the fingerprint as 32 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(self) -> String {
        encode_hex(&self.0)
    }

    /// Parses 32 hexadecimal characters into a [`Fingerprint`].
    pub fn from_hex(s: &str) -> Result<Self, FingerprintParseError> {
        let bytes = decode_hex_array::<16>(s).ok_or(FingerprintParseError)?;
        Ok(Self(bytes))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.to_hex())
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Fingerprint {
    type Err = FingerprintParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

/// Error returned when parsing an invalid hexadecimal fingerprint string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FingerprintParseError;

impl fmt::Display for FingerprintParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected 32 hexadecimal characters for fingerprint")
    }
}

impl std::error::Error for FingerprintParseError {}

/// Derives the 16-byte [`Fingerprint`] of a 32-byte Curve25519 static public key.
#[must_use]
pub fn fingerprint_from_pubkey(pubkey: &[u8; 32]) -> Fingerprint {
    let mut hasher = Blake2s256::new();
    hasher.update(FP_DOMAIN);
    hasher.update(pubkey);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    Fingerprint(out)
}

/// Derives a deterministic initial group ID from the two founding members'
/// fingerprints, independent of which peer initiated pairing.
#[must_use]
pub fn derive_group_id(a: Fingerprint, b: Fingerprint) -> String {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let mut hasher = Blake2s256::new();
    hasher.update(GROUP_ID_DOMAIN);
    hasher.update(lo.as_bytes());
    hasher.update(hi.as_bytes());
    let digest = hasher.finalize();
    format!("grp-{}", encode_hex(&digest[..8]))
}

/// Derives a uniform, handshake-bound 6-digit decimal verification code from
/// the Noise `handshake_hash`.
#[must_use]
pub fn derive_pairing_code(handshake_hash: &[u8]) -> String {
    let mut counter: u32 = 0;
    loop {
        let mut hasher = Blake2s256::new();
        hasher.update(CODE_DOMAIN);
        hasher.update(handshake_hash);
        hasher.update(counter.to_le_bytes());
        let digest = hasher.finalize();

        let (chunks, _) = digest.as_chunks::<4>();
        for &word in chunks {
            let sample = u32::from_le_bytes(word);
            if sample < REJECTION_LIMIT {
                return format!("{:06}", sample % 1_000_000);
            }
        }
        counter = counter.wrapping_add(1);
    }
}

/// Derives a 32-byte module-specific symmetric key bound to both peers' static
/// Curve25519 keys, the Noise `handshake_hash`, and `module_name`.
#[must_use]
pub fn derive_module_key(
    local_priv: &[u8; 32],
    peer_pub: &[u8; 32],
    handshake_hash: &[u8],
    module_name: &str,
) -> [u8; 32] {
    use snow::params::DHChoice;
    use snow::resolvers::{CryptoResolver, DefaultResolver};

    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .expect("Curve25519 DH must be available");
    dh.set(local_priv);
    let mut shared = [0u8; 32];
    let _ = dh.dh(peer_pub, &mut shared);

    let mut hasher = Blake2s256::new();
    hasher.update(b"omniput-module-key-v1\0");
    hasher.update(shared);
    hasher.update((handshake_hash.len() as u32).to_le_bytes());
    hasher.update(handshake_hash);
    hasher.update(module_name.as_bytes());
    hasher.finalize().into()
}

/// Time-limited acceptance window for incoming Noise XX pairing requests.
#[derive(Debug, Default)]
pub struct PairingWindow {
    deadline: Option<BootTime>,
}

impl PairingWindow {
    /// Creates a closed pairing window.
    #[must_use]
    pub const fn new() -> Self {
        Self { deadline: None }
    }

    /// Opens (or extends) the pairing window until `now + duration`.
    pub fn open_for(&mut self, now: BootTime, duration: Duration) {
        self.deadline = Some(now + duration);
    }

    /// Immediately closes the pairing window.
    pub fn close(&mut self) {
        self.deadline = None;
    }

    /// Returns `true` if pairing is currently accepted at `now`.
    #[must_use]
    pub fn is_open(&self, now: BootTime) -> bool {
        self.deadline.is_some_and(|d| now < d)
    }

    /// Returns the remaining open duration at `now`, or `None` if closed.
    #[must_use]
    pub fn remaining(&self, now: BootTime) -> Option<Duration> {
        self.deadline
            .and_then(|d| d.checked_duration_since(now))
            .filter(|rem| !rem.is_zero())
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub(crate) fn decode_hex_array<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let bytes = s.as_bytes();
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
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
    fn code_derivation_is_deterministic_6_digits_and_sensitive_to_hash() {
        let h1 = [0x11u8; 32];
        let mut h2 = h1;
        h2[31] ^= 0x01;

        let c1 = derive_pairing_code(&h1);
        let c1_again = derive_pairing_code(&h1);
        let c2 = derive_pairing_code(&h2);

        assert_eq!(c1, c1_again);
        assert_eq!(c1.len(), 6);
        assert!(c1.bytes().all(|b| b.is_ascii_digit()));
        assert_ne!(c1, c2);
    }

    #[test]
    fn derive_module_key_matches_across_peers_and_separates_modules() {
        use snow::Builder;
        let params = "Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap();
        let kp_a = Builder::new(params).generate_keypair().unwrap();
        let kp_b = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap())
            .generate_keypair()
            .unwrap();
        let priv_a: [u8; 32] = kp_a.private.try_into().unwrap();
        let pub_a: [u8; 32] = kp_a.public.try_into().unwrap();
        let priv_b: [u8; 32] = kp_b.private.try_into().unwrap();
        let pub_b: [u8; 32] = kp_b.public.try_into().unwrap();
        let hh = [0x42u8; 32];

        let k_ab = derive_module_key(&priv_a, &pub_b, &hh, "audio");
        let k_ba = derive_module_key(&priv_b, &pub_a, &hh, "audio");
        assert_eq!(k_ab, k_ba);

        let k_other_mod = derive_module_key(&priv_a, &pub_b, &hh, "clipboard");
        assert_ne!(k_ab, k_other_mod);

        let hh2 = [0x99u8; 32];
        assert_ne!(k_ab, derive_module_key(&priv_a, &pub_b, &hh2, "audio"));
    }

    #[test]
    fn fingerprint_round_trips_hex() {
        let pk = [0x42u8; 32];
        let fp = fingerprint_from_pubkey(&pk);
        let hex = fp.to_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(Fingerprint::from_hex(&hex).unwrap(), fp);
        assert!(Fingerprint::from_hex("too-short").is_err());
    }

    #[test]
    fn pairing_window_opens_and_expires() {
        let t0 = BootTime::ZERO;
        let mut win = PairingWindow::new();
        assert!(!win.is_open(t0));

        win.open_for(t0, Duration::from_secs(120));
        assert!(win.is_open(t0));
        assert!(win.is_open(t0 + Duration::from_secs(119)));
        assert!(!win.is_open(t0 + Duration::from_secs(120)));

        win.close();
        assert!(!win.is_open(t0));
    }
}
