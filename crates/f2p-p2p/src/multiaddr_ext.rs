//! The one multiaddr helper several subsystems read the same way: extract an
//! IP address from the front of a multiaddr.

use libp2p::{Multiaddr, multiaddr::Protocol};
use std::net::IpAddr;

/// Scan from the front, skip `/ip6zone`, and return at the first `/ip4` or
/// `/ip6`. Any other component first — including a zone not followed by an IP
/// — is not an IP address, reported as `None`.
///
/// Callers differ in what they do with the failure: the connection admission
/// check proceeds without a per-IP charge when the address does not parse,
/// while AutoNATv2's server treats it as "cannot compare".
pub(crate) fn to_ip(addr: &Multiaddr) -> Option<IpAddr> {
    for p in addr.iter() {
        match p {
            Protocol::Ip6zone(_) => continue,
            Protocol::Ip4(v4) => return Some(IpAddr::V4(v4)),
            Protocol::Ip6(v6) => return Some(IpAddr::V6(v6)),
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn to_ip_matches_ip_parsing() {
        assert_eq!(
            to_ip(&ma("/ip4/1.2.3.4/tcp/4001")),
            Some("1.2.3.4".parse().unwrap())
        );
        assert_eq!(
            to_ip(&ma("/ip6/2001:db8::1/tcp/4001")),
            Some("2001:db8::1".parse().unwrap())
        );
        // A leading zone is skipped; one not followed by IPv6 is an error.
        assert_eq!(
            to_ip(&ma("/ip6zone/eth0/ip6/fe80::1/tcp/4001")),
            Some("fe80::1".parse().unwrap())
        );
        // `to_ip` only skips zones; it accepts either IP family after them.
        assert_eq!(
            to_ip(&ma("/ip6zone/eth0/ip4/1.2.3.4/tcp/1")),
            Some("1.2.3.4".parse().unwrap())
        );
        assert_eq!(to_ip(&ma("/ip6zone/eth0")), None);
        // The first non-IP component ends the scan.
        assert_eq!(to_ip(&ma("/dns4/example.com/tcp/4001")), None);
        // The scan stops at the first IP, even if another follows.
        assert_eq!(
            to_ip(&ma("/ip4/1.2.3.4/ip6/::1/tcp/1")),
            Some("1.2.3.4".parse().unwrap())
        );
        assert_eq!(to_ip(&Multiaddr::empty()), None);
    }
}
