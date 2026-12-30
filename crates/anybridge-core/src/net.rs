//! Address classification helpers.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Lan,
    Tailscale,
    Bluetooth,
}

impl TransportKind {
    /// Higher wins when choosing between concurrent sessions to the same peer.
    pub fn priority(self) -> u8 {
        match self {
            TransportKind::Lan => 100,
            TransportKind::Tailscale => 80,
            TransportKind::Bluetooth => 50,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TransportKind::Lan => "lan",
            TransportKind::Tailscale => "tailscale",
            TransportKind::Bluetooth => "bluetooth",
        }
    }

    pub fn classify(addr: &SocketAddr) -> Self {
        if is_tailscale(&addr.ip()) { TransportKind::Tailscale } else { TransportKind::Lan }
    }
}

/// An address assigned to a local interface, with its prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LocalAddr {
    pub ip: IpAddr,
    pub prefix: u8,
}

pub fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

/// Tailscale CGNAT range 100.64.0.0/10 and ULA fd7a:115c:a1e0::/48.
pub fn is_tailscale(ip: &IpAddr) -> bool {
    match canonical(*ip) {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xC0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// Addresses worth advertising to peers / dialing.
pub fn is_usable(ip: &IpAddr) -> bool {
    match canonical(*ip) {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local()),
        IpAddr::V6(v6) => {
            let link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || link_local)
        }
    }
}

pub fn same_subnet(local: &LocalAddr, ip: &IpAddr) -> bool {
    match (canonical(local.ip), canonical(*ip)) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let p = local.prefix.min(32) as u32;
            if p == 0 {
                return false;
            }
            let mask = u32::MAX.checked_shl(32 - p).unwrap_or(0);
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let p = local.prefix.min(128) as u32;
            if p == 0 {
                return false;
            }
            let mask = u128::MAX.checked_shl(128 - p).unwrap_or(0);
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

/// Directed broadcast address for an IPv4 interface address.
pub fn directed_broadcast(local: &LocalAddr) -> Option<Ipv4Addr> {
    let IpAddr::V4(v4) = canonical(local.ip) else { return None };
    if local.prefix == 0 || local.prefix >= 31 {
        return None;
    }
    let host_mask = u32::MAX >> local.prefix;
    Some(Ipv4Addr::from(u32::from(v4) | host_mask))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert!(is_tailscale(&"100.101.102.103".parse().unwrap()));
        assert!(!is_tailscale(&"100.128.0.1".parse().unwrap()));
        assert!(is_tailscale(&"::ffff:100.64.0.1".parse().unwrap()));
        assert!(is_tailscale(&"fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(!is_usable(&"127.0.0.1".parse().unwrap()));
        assert!(!is_usable(&"fe80::1".parse().unwrap()));
        assert!(is_usable(&"192.168.1.5".parse().unwrap()));
    }

    #[test]
    fn subnets() {
        let l = LocalAddr { ip: "192.168.1.20".parse().unwrap(), prefix: 24 };
        assert!(same_subnet(&l, &"192.168.1.200".parse().unwrap()));
        assert!(!same_subnet(&l, &"192.168.2.1".parse().unwrap()));
        assert_eq!(directed_broadcast(&l), Some("192.168.1.255".parse().unwrap()));
    }
}
