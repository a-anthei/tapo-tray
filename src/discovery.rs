//! LAN discovery target computation and IP security validation.
//!
//! Ensures discovery reaches bulbs even on multi-homed Windows machines
//! (WSL / Docker / VPN adapters) or bridged APs that filter UDP broadcasts,
//! while rejecting any spoofed response pointing outside the local LAN.

use std::net::{IpAddr, Ipv4Addr};

/// Returns `true` only for RFC 1918 private or IPv4 link-local addresses.
///
/// Rejects public internet IPs, loopback, multicast, unspecified, and broadcast
/// addresses so a spoofed UDP discovery packet cannot redirect Tapo auth traffic
/// off the local network.
pub fn is_allowed_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_loopback()
                && !v4.is_unspecified()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && (v4.is_private() || v4.is_link_local())
        }
        IpAddr::V6(_) => false,
    }
}

/// Computes deduplicated directed UDP broadcast targets for all active LAN IPv4
/// interfaces, plus `255.255.255.255` as a final fallback.
pub fn compute_broadcast_targets(interfaces: &[(Ipv4Addr, Ipv4Addr)]) -> Vec<Ipv4Addr> {
    let mut targets = Vec::new();

    for &(ip, mask) in interfaces {
        if !is_allowed_lan_ip(IpAddr::V4(ip)) {
            continue;
        }
        let mask_u32 = u32::from(mask);
        if mask_u32 == 0 || mask_u32 == u32::MAX {
            continue;
        }
        let broadcast = Ipv4Addr::from(u32::from(ip) | !mask_u32);
        if !targets.contains(&broadcast) {
            targets.push(broadcast);
        }
    }

    if !targets.contains(&Ipv4Addr::BROADCAST) {
        targets.push(Ipv4Addr::BROADCAST);
    }

    targets
}

/// Computes local host unicast IPs for a fallback UDP 20002 sweep when an AP
/// filters wired-to-wireless broadcasts.
///
/// Caps each active private interface to its local `/24` window (at most 254
/// hosts) so wide `/16` or `/20` subnets never trigger large scans. Narrower
/// subnets (e.g. `/25`, `/28`) stay strictly within their subnet mask.
pub fn compute_unicast_fallback_ips(interfaces: &[(Ipv4Addr, Ipv4Addr)]) -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();

    for &(ip, mask) in interfaces {
        if !ip.is_private() {
            continue;
        }
        let ip_u32 = u32::from(ip);
        let mask_u32 = u32::from(mask);
        if mask_u32 == 0 || mask_u32 == u32::MAX {
            continue;
        }

        // Restrict to at most a /24 window around the interface's own IP.
        let effective_mask = mask_u32 | 0xFFFF_FF00;
        let network = ip_u32 & effective_mask;
        let broadcast = network | !effective_mask;

        if broadcast <= network + 1 {
            continue;
        }

        for host in (network + 1)..broadcast {
            if host == ip_u32 {
                continue;
            }
            let candidate = Ipv4Addr::from(host);
            if !ips.contains(&candidate) {
                ips.push(candidate);
            }
        }
    }

    ips
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_ip_filter_allows_only_rfc1918_and_link_local() {
        assert!(is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(
            192, 168, 1, 42
        ))));
        assert!(is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 4, 9))));
        assert!(is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 2))));

        // Reject public, loopback, broadcast, unspecified, multicast, IPv6
        assert!(!is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::BROADCAST)));
        assert!(!is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(!is_allowed_lan_ip(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1))));
        assert!(!is_allowed_lan_ip(IpAddr::V6(
            std::net::Ipv6Addr::LOCALHOST
        )));
    }

    #[test]
    fn broadcast_targets_deduplicate_and_filter_non_lan() {
        let ifaces = vec![
            (
                Ipv4Addr::new(192, 168, 1, 15),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
            (
                Ipv4Addr::new(192, 168, 1, 99),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
            (Ipv4Addr::new(10, 0, 2, 10), Ipv4Addr::new(255, 255, 254, 0)),
            (Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(255, 0, 0, 0)),
            (Ipv4Addr::new(8, 8, 8, 8), Ipv4Addr::new(255, 255, 255, 0)),
        ];

        let targets = compute_broadcast_targets(&ifaces);
        assert_eq!(
            targets,
            vec![
                Ipv4Addr::new(192, 168, 1, 255),
                Ipv4Addr::new(10, 0, 3, 255),
                Ipv4Addr::BROADCAST,
            ]
        );
    }

    #[test]
    fn broadcast_targets_always_include_limited_broadcast() {
        assert_eq!(compute_broadcast_targets(&[]), vec![Ipv4Addr::BROADCAST]);
    }

    #[test]
    fn unicast_fallback_caps_wide_subnets_to_24_and_excludes_self() {
        let ifaces = vec![(Ipv4Addr::new(10, 12, 34, 5), Ipv4Addr::new(255, 0, 0, 0))];
        let ips = compute_unicast_fallback_ips(&ifaces);
        assert_eq!(ips.len(), 253); // 1..=254 minus .5
        assert!(ips.contains(&Ipv4Addr::new(10, 12, 34, 1)));
        assert!(ips.contains(&Ipv4Addr::new(10, 12, 34, 254)));
        assert!(!ips.contains(&Ipv4Addr::new(10, 12, 34, 5)));
        assert!(!ips.contains(&Ipv4Addr::new(10, 12, 34, 0)));
        assert!(!ips.contains(&Ipv4Addr::new(10, 12, 34, 255)));
    }

    #[test]
    fn unicast_fallback_respects_narrow_subnets() {
        // 192.168.1.16/28 -> network .16, broadcast .31, hosts .17..=.30 (14 hosts minus self = 13)
        let ifaces = vec![(
            Ipv4Addr::new(192, 168, 1, 20),
            Ipv4Addr::new(255, 255, 255, 240),
        )];
        let ips = compute_unicast_fallback_ips(&ifaces);
        assert_eq!(ips.len(), 13);
        assert!(ips.contains(&Ipv4Addr::new(192, 168, 1, 17)));
        assert!(ips.contains(&Ipv4Addr::new(192, 168, 1, 30)));
        assert!(!ips.contains(&Ipv4Addr::new(192, 168, 1, 20)));
        assert!(!ips.contains(&Ipv4Addr::new(192, 168, 1, 16)));
        assert!(!ips.contains(&Ipv4Addr::new(192, 168, 1, 31)));
    }
}
