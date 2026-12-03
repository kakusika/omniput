//! Local unicast address enumeration, container/bridge filtering, and
//! deterministic peer candidate ranking.
//!
//! # Address Filtering & Ranking Rules
//!
//! ## Local address enumeration (`enumerate_local_unicast_ips`)
//! When a daemon is bound to an unspecified address (`0.0.0.0` or `::`), it
//! enumerates its own usable unicast IP addresses at startup and on OS
//! interface changes, excluding:
//! 1. Interfaces reported operationally down (`IfOperStatus::Down`).
//! 2. Unspecified (`0.0.0.0`, `::`), multicast, and IPv4 broadcast addresses.
//! 3. Loopback addresses (`127.0.0.0/8`, `::1`).
//! 4. Link-local addresses (`169.254.0.0/16`, `fe80::/10`).
//! 5. Known container, VM, and hypervisor bridge interfaces identified by
//!    interface name (Linux: `docker*`, `br-*`, `veth*`, `virbr*`, `lxcbr*`,
//!    `lxdbr*`, `incusbr*`, `podman*`, `cni*`, `flannel*`, `kube*`, `vboxnet*`,
//!    `vmnet*`; Windows: `vEthernet (Default Switch)`, `vEthernet (WSL*)`,
//!    `VMware Network Adapter*`, `VirtualBox Host-Only*`, `Hyper-V Virtual
//!    Ethernet*`).
//! 6. IPv6 addresses when the socket is bound to IPv4 `0.0.0.0` (an IPv4-only
//!    socket cannot receive IPv6 datagrams).
//!
//! When bound to a specific non-unspecified address (e.g. `--listen
//! 192.168.1.10:24950` or `127.0.0.1:0` in tests), only that bound address is
//! advertised.
//!
//! ## Discovery & Peer Candidate Ranking (`rank_ip_addrs`, `rank_peer_candidates`)
//! Remote addresses received via mDNS or `addr_hints` do not include interface
//! names, so ranking classifies IPs into strict preference buckets:
//! 0. **Routable unicast** (non-bridge, non-link-local, non-loopback):
//!    - `LanPrivateIpv4`: `192.168.0.0/16` (excluding libvirt `192.168.122.0/24`),
//!      `10.0.0.0/8` (excluding podman `10.88.0.0/16` and CNI `10.42.0.0/16`),
//!      `172.16.0.0/16`.
//!    - `OverlayOrGlobalIpv4`: RFC 6598 CGNAT (`100.64.0.0/10`, e.g. Tailscale)
//!      and global unicast IPv4.
//!    - `RoutableIpv6`: global (`2000::/3`), Tailscale/ULA (`fc00::/7`).
//! 1. **Loopback** (`127.0.0.0/8`, `::1`): kept below real routable addresses
//!    so loopback test harnesses work without beating LAN/overlay addresses.
//! 2. **Likely container/virtual bridge subnets**: `172.17.0.0/16..=172.31.0.0/16`
//!    (Docker/WSL/Hyper-V), `192.168.122.0/24` (libvirt), `10.88.0.0/16` (podman),
//!    `10.42.0.0/16` (k3s/CNI). Never preferred over routable LAN or overlay IPs.
//! 3. **Link-local** (`169.254.0.0/16`, `fe80::/10`): lowest fallback only.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use if_addrs::IfOperStatus;

/// Preference tier for an IP address when ordering discovery results or peer
/// reconnect candidates. Lower numeric values are preferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IpAddrTier {
    LanPrivateIpv4 = 0,
    OverlayOrGlobalIpv4 = 1,
    RoutableIpv6 = 2,
    Loopback = 3,
    VirtualBridge = 4,
    LinkLocal = 5,
}

/// Lightweight interface descriptor for pure filtering and unit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalInterfaceAddr<'a> {
    pub name: &'a str,
    pub ip: IpAddr,
    pub is_down: bool,
}

/// Returns `true` if `name` reliably identifies a container, VM, or hypervisor
/// virtual bridge interface whose address should not be advertised to peers.
#[must_use]
pub fn is_virtual_bridge_interface_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const LINUX_PREFIXES: &[&str] = &[
        "docker", "br-", "veth", "virbr", "lxcbr", "lxdbr", "incusbr", "podman", "cni", "flannel",
        "kube", "vboxnet", "vmnet",
    ];
    if LINUX_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    const WIN_SUBSTRS: &[&str] = &[
        "vethernet (default switch)",
        "vethernet (wsl",
        "vmware network adapter",
        "virtualbox host-only",
        "hyper-v virtual ethernet",
    ];
    WIN_SUBSTRS.iter().any(|s| lower.contains(s))
}

/// Returns `true` if `ip` belongs to a well-known container or VM bridge subnet.
#[must_use]
pub const fn is_likely_bridge_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            // Docker default (172.17.0.0/16) and Docker Compose / Hyper-V / WSL
            // internal switches (172.18.0.0/16..=172.31.0.0/16).
            (a == 172 && b >= 17 && b <= 31)
                // libvirt default bridge (virbr0)
                || (a == 192 && b == 168 && c == 122)
                // podman default bridge (podman0)
                || (a == 10 && b == 88)
                // k3s / flannel / CNI default pod network
                || (a == 10 && b == 42)
        }
        IpAddr::V6(_) => false,
    }
}

/// Returns `true` if `ip` is in RFC 6598 CGNAT (`100.64.0.0/10`, used by
/// Tailscale and similar overlay networks).
#[must_use]
pub const fn is_cgnat_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 100 && (b & 0b1100_0000) == 64
}

/// Returns `true` if `ip` is IPv6 link-local (`fe80::/10`).
#[must_use]
pub const fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// Returns `true` if `ip` is a usable unicast address (not unspecified,
/// multicast, or IPv4 broadcast).
#[must_use]
pub const fn is_usable_unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_unspecified() && !v4.is_multicast() && !v4.is_broadcast(),
        IpAddr::V6(v6) => !v6.is_unspecified() && !v6.is_multicast(),
    }
}

/// Returns `true` if `ip` is a link-local address (`169.254.0.0/16` or `fe80::/10`).
#[must_use]
pub const fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => is_ipv6_link_local(v6),
    }
}

/// Classifies an [`IpAddr`] into its [`IpAddrTier`].
#[must_use]
pub const fn classify_ip_tier(ip: IpAddr) -> IpAddrTier {
    if ip.is_loopback() {
        return IpAddrTier::Loopback;
    }
    if is_link_local(ip) {
        return IpAddrTier::LinkLocal;
    }
    if is_likely_bridge_ip(ip) {
        return IpAddrTier::VirtualBridge;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_private() {
                IpAddrTier::LanPrivateIpv4
            } else {
                // Covers RFC 6598 CGNAT / Tailscale (100.64.0.0/10) and global IPv4.
                IpAddrTier::OverlayOrGlobalIpv4
            }
        }
        IpAddr::V6(_) => IpAddrTier::RoutableIpv6,
    }
}

fn canonical_ip_bytes(ip: IpAddr) -> [u8; 17] {
    let mut out = [0u8; 17];
    match ip {
        IpAddr::V4(v4) => {
            out[0] = 4;
            out[1..5].copy_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out[0] = 6;
            out[1..17].copy_from_slice(&v6.octets());
        }
    }
    out
}

/// Filters and ranks usable unicast IP addresses from `addrs` in-place,
/// removing unspecified, multicast, broadcast, and duplicate addresses.
pub fn rank_ip_addrs(addrs: &mut Vec<IpAddr>) {
    addrs.retain(|ip| is_usable_unicast(*ip));
    addrs.sort_by_key(|ip| (classify_ip_tier(*ip), canonical_ip_bytes(*ip)));
    addrs.dedup();
}

/// Pure local-interface address filter documented in this module's header.
#[must_use]
pub fn filter_usable_interface_ips<'a>(
    ifaces: impl IntoIterator<Item = LocalInterfaceAddr<'a>>,
    listen_ip: IpAddr,
) -> Vec<IpAddr> {
    if !listen_ip.is_unspecified() {
        return if is_usable_unicast(listen_ip) {
            vec![listen_ip]
        } else {
            Vec::new()
        };
    }

    let allow_v6 = matches!(listen_ip, IpAddr::V6(_));
    let mut out = Vec::new();
    for iface in ifaces {
        if iface.is_down {
            continue;
        }
        if !allow_v6 && iface.ip.is_ipv6() {
            continue;
        }
        if !is_usable_unicast(iface.ip) || iface.ip.is_loopback() || is_link_local(iface.ip) {
            continue;
        }
        if is_virtual_bridge_interface_name(iface.name) {
            continue;
        }
        out.push(iface.ip);
    }
    rank_ip_addrs(&mut out);
    out
}

/// Enumerates usable local unicast IPs on this host suitable for publishing as
/// address hints and mDNS records.
#[must_use]
pub fn enumerate_local_unicast_ips(listen_ip: IpAddr) -> Vec<IpAddr> {
    if !listen_ip.is_unspecified() {
        return if is_usable_unicast(listen_ip) {
            vec![listen_ip]
        } else {
            Vec::new()
        };
    }
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    filter_usable_interface_ips(
        ifaces.iter().map(|iface| LocalInterfaceAddr {
            name: &iface.name,
            ip: iface.addr.ip(),
            is_down: matches!(iface.oper_status, IfOperStatus::Down),
        }),
        listen_ip,
    )
}

/// Enumerates usable local `SocketAddr` hints bound to `listen_addr.port()`.
#[must_use]
pub fn enumerate_local_addr_hints(listen_addr: SocketAddr) -> Vec<SocketAddr> {
    if listen_addr.port() == 0 {
        return Vec::new();
    }
    enumerate_local_unicast_ips(listen_addr.ip())
        .into_iter()
        .map(|ip| SocketAddr::new(ip, listen_addr.port()))
        .collect()
}

/// Builds a deduplicated, ranked candidate `SocketAddr` list for connecting to
/// a peer from its last working address, live mDNS discovery addresses, and
/// group `addr_hints`.
///
/// Container/virtual bridge subnets and link-local addresses are always placed
/// behind routable LAN, overlay (e.g. Tailscale), and global addresses — even
/// if a bridge address was previously recorded or discovered first.
#[must_use]
pub fn rank_peer_candidates(
    last_working: Option<SocketAddr>,
    discovered: &[SocketAddr],
    addr_hints: &[SocketAddr],
) -> Vec<SocketAddr> {
    #[derive(Clone, Copy)]
    struct Entry {
        addr: SocketAddr,
        is_last_working: bool,
        source_rank: u8,
    }

    let mut by_addr: Vec<Entry> = Vec::new();
    let mut push = |addr: SocketAddr, is_last_working: bool, source_rank: u8| {
        if addr.port() == 0 || !is_usable_unicast(addr.ip()) {
            return;
        }
        if let Some(existing) = by_addr.iter_mut().find(|e| e.addr == addr) {
            existing.is_last_working |= is_last_working;
            existing.source_rank = existing.source_rank.min(source_rank);
        } else {
            by_addr.push(Entry {
                addr,
                is_last_working,
                source_rank,
            });
        }
    };

    if let Some(addr) = last_working {
        push(addr, true, 0);
    }
    for &addr in discovered {
        push(addr, false, 1);
    }
    for &addr in addr_hints {
        push(addr, false, 2);
    }

    by_addr.sort_by_key(|e| {
        let tier = classify_ip_tier(e.addr.ip());
        let bucket: u8 = match tier {
            IpAddrTier::LanPrivateIpv4
            | IpAddrTier::OverlayOrGlobalIpv4
            | IpAddrTier::RoutableIpv6 => 0,
            IpAddrTier::Loopback => 1,
            IpAddrTier::VirtualBridge => 2,
            IpAddrTier::LinkLocal => 3,
        };
        // Within Bucket 0 (routable), prefer the last working routable address
        // first, then LAN IPv4 < Overlay/Global IPv4 < Routable IPv6, then source.
        let not_last_working_routable = if bucket == 0 && e.is_last_working {
            0u8
        } else {
            1u8
        };
        (
            bucket,
            not_last_working_routable,
            tier,
            e.source_rank,
            canonical_ip_bytes(e.addr.ip()),
            e.addr.port(),
        )
    });

    let mut seen = HashSet::with_capacity(by_addr.len());
    by_addr
        .into_iter()
        .filter(|e| seen.insert(e.addr))
        .map(|e| e.addr)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_interface_filter_excludes_loopback_link_local_down_and_bridges() {
        let ifaces = [
            LocalInterfaceAddr {
                name: "lo",
                ip: "127.0.0.1".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "docker0",
                ip: "172.17.0.1".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "br-9a8b7c",
                ip: "172.20.0.1".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "virbr0",
                ip: "192.168.122.1".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "vEthernet (Default Switch)",
                ip: "172.25.16.1".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "eth0",
                ip: "169.254.10.2".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "wlan0",
                ip: "192.168.1.99".parse().unwrap(),
                is_down: true,
            },
            LocalInterfaceAddr {
                name: "tailscale0",
                ip: "100.64.12.34".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "enp3s0",
                ip: "192.168.1.42".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "enp3s0",
                ip: "fe80::1".parse().unwrap(),
                is_down: false,
            },
            LocalInterfaceAddr {
                name: "tailscale0",
                ip: "fd7a:115c:a1e0::1".parse().unwrap(),
                is_down: false,
            },
        ];

        // IPv4 unspecified bind keeps usable IPv4 LAN + Tailscale only.
        let v4_only = filter_usable_interface_ips(ifaces, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(
            v4_only,
            vec![
                "192.168.1.42".parse::<IpAddr>().unwrap(),
                "100.64.12.34".parse::<IpAddr>().unwrap(),
            ]
        );

        // IPv6 unspecified bind keeps usable IPv4 + routable IPv6, still excluding bridges/link-local.
        let dual = filter_usable_interface_ips(ifaces, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        assert_eq!(
            dual,
            vec![
                "192.168.1.42".parse::<IpAddr>().unwrap(),
                "100.64.12.34".parse::<IpAddr>().unwrap(),
                "fd7a:115c:a1e0::1".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn peer_candidate_ranking_prefers_routable_lan_and_tailscale_and_never_bridge() {
        let lan: SocketAddr = "192.168.1.50:24950".parse().unwrap();
        let tailscale: SocketAddr = "100.64.5.6:24950".parse().unwrap();
        let bridge_docker: SocketAddr = "172.17.0.1:24950".parse().unwrap();
        let bridge_libvirt: SocketAddr = "192.168.122.1:24950".parse().unwrap();
        let link_local: SocketAddr = "169.254.1.2:24950".parse().unwrap();

        // Even if a bridge was recorded as last_working and listed first in discovery,
        // routable LAN and Tailscale strictly outrank it.
        let ranked = rank_peer_candidates(
            Some(bridge_docker),
            &[bridge_libvirt, tailscale, link_local],
            &[lan, bridge_docker],
        );
        assert_eq!(
            ranked,
            vec![lan, tailscale, bridge_docker, bridge_libvirt, link_local]
        );

        // When last_working is a routable Tailscale address, it stays #1 while LAN
        // remains ranked ahead of any bridge fallback.
        let ranked_roamed = rank_peer_candidates(
            Some(tailscale),
            &[bridge_docker, lan],
            &[lan, tailscale, bridge_docker],
        );
        assert_eq!(ranked_roamed, vec![tailscale, lan, bridge_docker]);
    }
}
