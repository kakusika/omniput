//! mDNS / DNS-SD peer discovery (`_omniput._udp.local.`).
//!
//! Uses `mdns-sd` (`default-features = false`, zero async runtime) for live LAN
//! advertisement and browsing on Linux and Windows. All record construction,
//! TXT wire encoding/decoding, and metadata parsing live in pure functions so
//! they can be unit-tested thoroughly without touching multicast sockets.

use std::net::{IpAddr, SocketAddr};

use mdns_sd::{
    ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo, TxtProperties,
    instance_name_unescaped,
};
use thiserror::Error;

use crate::NetError;
use crate::addrs::rank_ip_addrs;
use crate::pairing::Fingerprint;

/// DNS-SD service type advertised by omniput nodes.
pub const SERVICE_TYPE: &str = "_omniput._udp.local.";

/// Protocol version string placed in the DNS-SD `ver` TXT property.
pub const PROTOCOL_VERSION_STR: &str = "2";

const TXT_KEY_VERSION: &str = "ver";
const TXT_KEY_NAME: &str = "name";
const TXT_KEY_FINGERPRINT: &str = "fp";

/// Errors produced when building or parsing DNS-SD records.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DiscoveryError {
    #[error("device name must not be empty")]
    EmptyDeviceName,
    #[error("device name `{0}` exceeds DNS-SD TXT 255-byte entry limit or contains control chars")]
    InvalidDeviceName(String),
    #[error("service info error: {0}")]
    ServiceInfo(String),
    #[error("missing required TXT property `{0}`")]
    MissingTxtProperty(&'static str),
    #[error("unsupported protocol version `{0}`")]
    UnsupportedVersion(String),
    #[error("invalid peer fingerprint in TXT record")]
    InvalidFingerprint,
    #[error("malformed DNS-SD TXT wire bytes")]
    MalformedTxtWire,
    #[error("discovered service has no IP addresses")]
    NoAddresses,
}

/// Pure description of an omniput node's mDNS/DNS-SD advertisement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAdvertisement {
    pub instance_name: String,
    pub host_name: String,
    pub port: u16,
    pub device_name: String,
    pub protocol_version: String,
    pub fingerprint: Fingerprint,
    pub ips: Vec<IpAddr>,
}

/// A discovered omniput peer parsed from DNS-SD properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub fullname: String,
    pub instance_name: String,
    pub host_name: String,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
    pub device_name: String,
    pub protocol_version: String,
    pub fingerprint: Fingerprint,
}

impl DiscoveredPeer {
    /// Returns all discovered [`SocketAddr`]s ordered deterministically by
    /// preference (routable LAN IPv4, overlay/global IPv4, routable IPv6,
    /// loopback, bridge subnets, link-local).
    #[must_use]
    pub fn ranked_addrs(&self) -> Vec<SocketAddr> {
        let mut addrs = self.addresses.clone();
        rank_ip_addrs(&mut addrs);
        addrs
            .into_iter()
            .map(|ip| SocketAddr::new(ip, self.port))
            .collect()
    }

    /// Selects the preferred [`SocketAddr`] (preferring routable LAN/overlay
    /// addresses over bridge and link-local addresses) for connecting to this peer.
    #[must_use]
    pub fn preferred_addr(&self) -> Option<SocketAddr> {
        self.ranked_addrs().into_iter().next()
    }
}

/// Validates a device name for safe inclusion in a DNS-SD TXT `name=...` entry.
pub fn validate_device_name(name: &str) -> Result<(), DiscoveryError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(DiscoveryError::EmptyDeviceName);
    }
    if name.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(DiscoveryError::InvalidDeviceName(name.to_string()));
    }
    // RFC 6763 Section 6.1: `key=value` must fit in a single 255-byte TXT string.
    if TXT_KEY_NAME.len() + 1 + name.len() > 255 {
        return Err(DiscoveryError::InvalidDeviceName(name.to_string()));
    }
    Ok(())
}

impl ServiceAdvertisement {
    /// Builds a validated [`ServiceAdvertisement`] for the local node.
    pub fn new(
        device_name: impl Into<String>,
        port: u16,
        fingerprint: Fingerprint,
        ips: Vec<IpAddr>,
    ) -> Result<Self, DiscoveryError> {
        let device_name = device_name.into();
        validate_device_name(&device_name)?;

        let fp_hex = fingerprint.to_hex();
        let short_fp = &fp_hex[..8];
        let instance_name = format!("{device_name}-{short_fp}");
        let host_label = sanitize_host_label(&device_name);
        let host_name = format!("{host_label}.local.");

        Ok(Self {
            instance_name,
            host_name,
            port,
            device_name,
            protocol_version: PROTOCOL_VERSION_STR.to_string(),
            fingerprint,
            ips,
        })
    }

    /// Returns the DNS-SD TXT key/value pairs (`ver`, `name`, `fp`).
    #[must_use]
    pub fn to_txt_properties(&self) -> [(&'static str, String); 3] {
        [
            (TXT_KEY_VERSION, self.protocol_version.clone()),
            (TXT_KEY_NAME, self.device_name.clone()),
            (TXT_KEY_FINGERPRINT, self.fingerprint.to_hex()),
        ]
    }

    /// Encodes the advertisement's TXT properties into RFC 1035 / RFC 6763 wire
    /// RDATA (length-prefixed `key=value` strings).
    pub fn encode_txt_rdata(&self) -> Result<Vec<u8>, DiscoveryError> {
        let props = self.to_txt_properties();
        let pairs: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();
        encode_txt_rdata(&pairs)
    }

    /// Converts this advertisement into an `mdns_sd::ServiceInfo` without
    /// opening any socket.
    pub fn to_service_info(&self) -> Result<ServiceInfo, DiscoveryError> {
        let props = self.to_txt_properties();
        let mut info = ServiceInfo::new(
            SERVICE_TYPE,
            &self.instance_name,
            &self.host_name,
            self.ips.as_slice(),
            self.port,
            &props[..],
        )
        .map_err(|err| DiscoveryError::ServiceInfo(err.to_string()))?;
        if self.ips.is_empty() {
            info = info.enable_addr_auto();
        }
        Ok(info)
    }
}

/// Pure RFC 6763 TXT RDATA encoder (`[len, b"key=value", ...]`).
pub fn encode_txt_rdata(entries: &[(&str, &str)]) -> Result<Vec<u8>, DiscoveryError> {
    let mut out = Vec::new();
    for &(key, val) in entries {
        if key.is_empty() || !key.is_ascii() || key.contains('=') {
            return Err(DiscoveryError::MalformedTxtWire);
        }
        let total = key.len() + 1 + val.len();
        let len_u8 = u8::try_from(total).map_err(|_| DiscoveryError::MalformedTxtWire)?;
        out.push(len_u8);
        out.extend_from_slice(key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(val.as_bytes());
    }
    Ok(out)
}

/// Pure RFC 6763 TXT RDATA decoder returning `(key, value)` pairs.
pub fn decode_txt_rdata(rdata: &[u8]) -> Result<Vec<(String, String)>, DiscoveryError> {
    let mut pairs = Vec::new();
    let mut pos = 0;
    while pos < rdata.len() {
        let len = rdata[pos] as usize;
        pos += 1;
        if pos + len > rdata.len() {
            return Err(DiscoveryError::MalformedTxtWire);
        }
        let slice = &rdata[pos..pos + len];
        pos += len;
        if slice.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(slice).map_err(|_| DiscoveryError::MalformedTxtWire)?;
        if let Some((k, v)) = text.split_once('=') {
            pairs.push((k.to_string(), v.to_string()));
        } else {
            pairs.push((text.to_string(), String::new()));
        }
    }
    Ok(pairs)
}

/// Parses a [`DiscoveredPeer`] from raw resolved fields and TXT key/value pairs.
pub fn parse_discovered_peer<'a, I>(
    fullname: &str,
    host_name: &str,
    port: u16,
    mut addresses: Vec<IpAddr>,
    txt_pairs: I,
) -> Result<DiscoveredPeer, DiscoveryError>
where
    I: IntoIterator<Item = (&'a str, Option<&'a str>)>,
{
    rank_ip_addrs(&mut addresses);
    if addresses.is_empty() {
        return Err(DiscoveryError::NoAddresses);
    }

    let mut version: Option<String> = None;
    let mut device_name: Option<String> = None;
    let mut fp: Option<Fingerprint> = None;

    for (key, val) in txt_pairs {
        let Some(val) = val else { continue };
        match key {
            TXT_KEY_VERSION => version = Some(val.to_string()),
            TXT_KEY_NAME => device_name = Some(val.to_string()),
            TXT_KEY_FINGERPRINT => {
                fp = Some(
                    Fingerprint::from_hex(val).map_err(|_| DiscoveryError::InvalidFingerprint)?,
                );
            }
            _ => {}
        }
    }

    let protocol_version = version.ok_or(DiscoveryError::MissingTxtProperty(TXT_KEY_VERSION))?;
    if protocol_version != PROTOCOL_VERSION_STR {
        return Err(DiscoveryError::UnsupportedVersion(protocol_version));
    }
    let device_name = device_name.ok_or(DiscoveryError::MissingTxtProperty(TXT_KEY_NAME))?;
    validate_device_name(&device_name)?;
    let fingerprint = fp.ok_or(DiscoveryError::MissingTxtProperty(TXT_KEY_FINGERPRINT))?;

    Ok(DiscoveredPeer {
        fullname: fullname.to_string(),
        instance_name: instance_name_unescaped(fullname),
        host_name: host_name.to_string(),
        port,
        addresses,
        device_name,
        protocol_version,
        fingerprint,
    })
}

/// Converts an `mdns_sd::ResolvedService` into a validated [`DiscoveredPeer`].
pub fn parse_resolved_service(
    resolved: &ResolvedService,
) -> Result<DiscoveredPeer, DiscoveryError> {
    let addresses: Vec<IpAddr> = resolved.addresses.iter().map(|s| s.to_ip_addr()).collect();
    let props: Vec<(&str, Option<&str>)> = txt_iter(&resolved.txt_properties).collect();
    parse_discovered_peer(
        &resolved.fullname,
        &resolved.host,
        resolved.port,
        addresses,
        props,
    )
}

fn txt_iter(props: &TxtProperties) -> impl Iterator<Item = (&str, Option<&str>)> {
    props
        .iter()
        .map(|p| (p.key(), p.val().map(|_| p.val_str())))
}

fn sanitize_host_label(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "omniput-node".to_string()
    } else {
        trimmed.chars().take(63).collect()
    }
}

/// Events emitted by [`MdnsDiscovery::browse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    PeerDiscovered(DiscoveredPeer),
    PeerRemoved { fullname: String },
}

/// Runtime mDNS/DNS-SD advertiser and browser backed by `mdns_sd::ServiceDaemon`.
///
/// Runs entirely on `mdns-sd`'s internal OS thread (no async runtime).
pub struct MdnsDiscovery {
    daemon: ServiceDaemon,
}

impl MdnsDiscovery {
    /// Starts the background mDNS daemon.
    pub fn new() -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(|err| NetError::Mdns(err.to_string()))?;
        Ok(Self { daemon })
    }

    /// Advertises the local omniput node on the LAN.
    pub fn advertise(&self, adv: &ServiceAdvertisement) -> Result<String, NetError> {
        let info = adv
            .to_service_info()
            .map_err(|err| NetError::Mdns(err.to_string()))?;
        let fullname = info.get_fullname().to_string();
        self.daemon
            .register(info)
            .map_err(|err| NetError::Mdns(err.to_string()))?;
        Ok(fullname)
    }

    /// Stops advertising `fullname`.
    pub fn unadvertise(&self, fullname: &str) -> Result<(), NetError> {
        let rx = self
            .daemon
            .unregister(fullname)
            .map_err(|err| NetError::Mdns(err.to_string()))?;
        let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        Ok(())
    }

    /// Starts browsing for `_omniput._udp.local.` services on the LAN,
    /// returning a synchronous receiver of [`DiscoveryEvent`]s.
    pub fn browse(&self) -> Result<std::sync::mpsc::Receiver<DiscoveryEvent>, NetError> {
        let (tx, out_rx) = std::sync::mpsc::channel();
        self.browse_into(tx)?;
        Ok(out_rx)
    }

    /// Refreshes mDNS interface bindings and restarts service browsing into an
    /// existing [`DiscoveryEvent`] sender (replacing any prior browse querier).
    pub fn refresh_browse(
        &self,
        out_tx: std::sync::mpsc::Sender<DiscoveryEvent>,
    ) -> Result<(), NetError> {
        let _ = self.daemon.enable_interface(mdns_sd::IfKind::All);
        self.browse_into(out_tx)
    }

    fn browse_into(&self, tx: std::sync::mpsc::Sender<DiscoveryEvent>) -> Result<(), NetError> {
        let rx = self
            .daemon
            .browse(SERVICE_TYPE)
            .map_err(|err| NetError::Mdns(err.to_string()))?;
        std::thread::Builder::new()
            .name("omniput-mdns-bridge".to_string())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    let mapped = match ev {
                        ServiceEvent::ServiceResolved(resolved) => {
                            let Ok(peer) = parse_resolved_service(&resolved) else {
                                continue;
                            };
                            DiscoveryEvent::PeerDiscovered(peer)
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            DiscoveryEvent::PeerRemoved { fullname }
                        }
                        _ => continue,
                    };
                    if tx.send(mapped).is_err() {
                        break;
                    }
                }
            })
            .map_err(NetError::Io)?;
        Ok(())
    }

    /// Gracefully shuts down the mDNS daemon.
    pub fn shutdown(self) -> Result<(), NetError> {
        let rx = self
            .daemon
            .shutdown()
            .map_err(|err| NetError::Mdns(err.to_string()))?;
        let _ = rx.recv_timeout(std::time::Duration::from_secs(1));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::fingerprint_from_pubkey;
    use std::net::Ipv4Addr;

    #[test]
    fn service_advertisement_and_txt_round_trip_without_network() {
        let fp = fingerprint_from_pubkey(&[0x55u8; 32]);
        let adv = ServiceAdvertisement::new(
            "My.Workstation",
            24950,
            fp,
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42))],
        )
        .unwrap();

        let info = adv.to_service_info().unwrap();
        assert_eq!(info.get_type(), SERVICE_TYPE);
        assert_eq!(info.get_port(), 24950);

        let wire = adv.encode_txt_rdata().unwrap();
        let decoded = decode_txt_rdata(&wire).unwrap();
        let pairs: Vec<(&str, Option<&str>)> = decoded
            .iter()
            .map(|(k, v)| (k.as_str(), Some(v.as_str())))
            .collect();

        let peer = parse_discovered_peer(
            info.get_fullname(),
            info.get_hostname(),
            info.get_port(),
            info.get_addresses().iter().copied().collect(),
            pairs,
        )
        .unwrap();

        assert_eq!(peer.device_name, "My.Workstation");
        assert_eq!(peer.protocol_version, PROTOCOL_VERSION_STR);
        assert_eq!(peer.fingerprint, fp);
        assert_eq!(
            peer.preferred_addr(),
            Some("192.168.1.42:24950".parse().unwrap())
        );
    }

    #[test]
    fn invalid_txt_records_and_oversized_names_are_rejected() {
        let fp = fingerprint_from_pubkey(&[0x11u8; 32]);
        assert_eq!(
            validate_device_name("   "),
            Err(DiscoveryError::EmptyDeviceName)
        );
        let too_long = "a".repeat(251); // "name=" (5) + 251 = 256 > 255
        assert!(matches!(
            validate_device_name(&too_long),
            Err(DiscoveryError::InvalidDeviceName(_))
        ));

        let fp_hex = fp.to_hex();
        let bad_ver = parse_discovered_peer(
            "x._omniput._udp.local.",
            "x.local.",
            24950,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            [
                ("ver", Some("99")),
                ("name", Some("x")),
                ("fp", Some(&fp_hex)),
            ],
        );
        assert_eq!(
            bad_ver,
            Err(DiscoveryError::UnsupportedVersion("99".to_string()))
        );

        let bad_fp = parse_discovered_peer(
            "x._omniput._udp.local.",
            "x.local.",
            24950,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            [
                ("ver", Some(PROTOCOL_VERSION_STR)),
                ("name", Some("x")),
                ("fp", Some("not-hex")),
            ],
        );
        assert_eq!(bad_fp, Err(DiscoveryError::InvalidFingerprint));
    }

    #[test]
    fn discovery_prefers_routable_lan_and_overlay_over_bridge_and_link_local() {
        let fp = fingerprint_from_pubkey(&[0x33u8; 32]);
        let fp_hex = fp.to_hex();
        let peer = parse_discovered_peer(
            "peer._omniput._udp.local.",
            "peer.local.",
            24950,
            vec![
                "169.254.1.5".parse().unwrap(),
                "172.17.0.1".parse().unwrap(),
                "fe80::1".parse().unwrap(),
                "100.64.9.8".parse().unwrap(),
                "192.168.122.1".parse().unwrap(),
                "192.168.1.77".parse().unwrap(),
            ],
            [
                ("ver", Some(PROTOCOL_VERSION_STR)),
                ("name", Some("peer")),
                ("fp", Some(&fp_hex)),
            ],
        )
        .unwrap();

        assert_eq!(
            peer.preferred_addr(),
            Some("192.168.1.77:24950".parse().unwrap())
        );
        assert_eq!(
            peer.ranked_addrs(),
            vec![
                "192.168.1.77:24950".parse().unwrap(),
                "100.64.9.8:24950".parse().unwrap(),
                "172.17.0.1:24950".parse().unwrap(),
                "192.168.122.1:24950".parse().unwrap(),
                "169.254.1.5:24950".parse().unwrap(),
                "[fe80::1]:24950".parse().unwrap(),
            ]
        );
    }
}
