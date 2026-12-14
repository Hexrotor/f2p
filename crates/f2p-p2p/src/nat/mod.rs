//! NAT port mapping.
//!
//! The feature has two layers:
//!
//! * [`table`] — the mapping table plus a background loop that renews every
//!   mapping every 20 s, refreshes the external IP every 15 s, and rediscovers
//!   the device after three consecutive `connection refused` failures.
//! * [`NatManager`] — the manager: mirror `Host.ListenAddresses()` into the
//!   mapping table and rewrite an internal listen address to its external
//!   equivalent for `Node::addrs()`.
//!
//! Backends are UPnP and NAT-PMP. There is no PCP backend: the NAT-PMP client
//! only recognises a PCP reply in order to reject it, and nothing here speaks
//! PCP.
//!
//! `libp2p-upnp` is not used for this: its renewal cadence is a fixed
//! `MAPPING_TIMEOUT = 1800 s` rather than 20 s, it maps only private IPv4
//! listen addresses rather than "global unicast or unspecified", and it has
//! no NAT-PMP backend at all.

pub mod device;
pub mod discover;
pub mod pmp;
pub mod table;
pub mod task;

pub use table::{Entry, Nat};

use std::net::IpAddr;

use libp2p::Multiaddr;

/// The piece that follows the host's listen addresses.
pub struct NatManager {
    nat: Nat,
    /// The current listen entries.
    tracked: std::collections::HashMap<Entry, bool>,
}

impl NatManager {
    /// Create the manager and discover a NAT device. Returns `None` when no
    /// NAT was found; the host then behaves as if port mapping were absent.
    pub async fn discover() -> Option<Self> {
        let device = discover::discover_gateway().await?;
        let nat = Nat::discover(device, std::sync::Arc::new(discover::rediscover_future));
        Some(Self {
            nat,
            tracked: std::collections::HashMap::new(),
        })
    }

    /// Clear the tracked flags, walk the current listen set, remove the
    /// entries that disappeared, then add the new `(protocol, port)` pairs.
    pub async fn sync(&mut self, listen_addrs: &[Multiaddr]) {
        for v in self.tracked.values_mut() {
            *v = false;
        }
        let mut new_entries = Vec::new();
        for maddr in listen_addrs {
            let Some(e) = entry_from_multiaddr(maddr) else {
                continue;
            };
            if let Some(tracked) = self.tracked.get_mut(&e) {
                *tracked = true;
            } else {
                new_entries.push(e);
            }
        }

        // Remove the stale ones first.
        let stale: Vec<Entry> = self
            .tracked
            .iter()
            .filter(|(_, v)| !**v)
            .map(|(e, _)| e.clone())
            .collect();
        for e in stale {
            let _ = self.nat.remove_mapping(&e.protocol, e.port).await;
            self.tracked.remove(&e);
        }

        // Then add the new ones.
        for e in new_entries {
            // A failure is logged and the entry is still tracked so the
            // renewal loop can retry it.
            if let Err(err) = self.nat.add_mapping(&e.protocol, e.port).await {
                tracing::error!(
                    protocol = %e.protocol,
                    port = e.port,
                    error = %err,
                    "failed to port-map"
                );
            }
            self.tracked.insert(e, false);
        }
    }

    /// Take an internal listen address, find its transport prefix (everything
    /// up to and including the first `/tcp` or `/udp`), and substitute the
    /// external address.
    ///
    /// The transport must be thin-waist (`IP4|IP6[/TCP|UDP]`), the internal IP
    /// must be global unicast or unspecified, and the returned address keeps
    /// whatever came after the transport (for a QUIC address that is
    /// `/quic-v1`, for WebTransport the whole tail).
    pub async fn get_mapping(&self, addr: &Multiaddr) -> Option<Multiaddr> {
        let (internal_ip, proto, port, rest) = split_transport(addr)?;
        // Only global unicast and unspecified addresses are mapped;
        // broadcast, multicast, etc. are not.
        if !is_global_unicast_or_unspecified(internal_ip) {
            return None;
        }
        let protocol = match proto {
            TransportProto::Tcp => "tcp",
            TransportProto::Udp => "udp",
        };
        let ext = self.nat.get_mapping(protocol, port).await?;
        let mut out = match ext.ip() {
            IpAddr::V4(v4) => Multiaddr::empty()
                .with(libp2p::multiaddr::Protocol::Ip4(v4))
                .with(match proto {
                    TransportProto::Tcp => libp2p::multiaddr::Protocol::Tcp(ext.port()),
                    TransportProto::Udp => libp2p::multiaddr::Protocol::Udp(ext.port()),
                }),
            IpAddr::V6(v6) => Multiaddr::empty()
                .with(libp2p::multiaddr::Protocol::Ip6(v6))
                .with(match proto {
                    TransportProto::Tcp => libp2p::multiaddr::Protocol::Tcp(ext.port()),
                    TransportProto::Udp => libp2p::multiaddr::Protocol::Udp(ext.port()),
                }),
        };
        for p in rest {
            out.push(p);
        }
        Some(out)
    }

    /// Stop the background loop, which deletes the mappings on its way out.
    pub async fn close(&self) {
        self.nat.close().await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportProto {
    Tcp,
    Udp,
}

/// Split an address at the first `/tcp` or `/udp`: the prefix must be a
/// thin-waist `IP4|IP6[/IP4|IP6]?[/TCP|UDP]`.
fn split_transport(
    addr: &Multiaddr,
) -> Option<(
    IpAddr,
    TransportProto,
    u16,
    Vec<libp2p::multiaddr::Protocol<'_>>,
)> {
    use libp2p::multiaddr::Protocol;
    let protos: Vec<Protocol> = addr.iter().collect();
    // The thin-waist test starts with the zone stripped: `[ip6zone, ip6,
    // ...]` is accepted and a zone not followed by an IPv6 address is
    // rejected. The component list below is compared after that rewrite, so
    // the zone simply does not participate in the thin-waist test.
    let protos: Vec<Protocol> = match protos.first() {
        Some(Protocol::Ip6zone(_)) => match protos.get(1) {
            Some(Protocol::Ip6(_)) => protos[1..].to_vec(),
            _ => return None,
        },
        _ => protos,
    };
    let mut ip: Option<IpAddr> = None;
    let mut idx = None;
    for (i, p) in protos.iter().enumerate() {
        match p {
            // The thin-waist prefix allows at most IP4|IP6 followed by
            // IP4|IP6, so a second IP is still inside the waist.
            Protocol::Ip4(v4) => {
                if ip.is_some() && idx.is_some() {
                    return None;
                }
                ip = Some(IpAddr::V4(*v4));
            }
            Protocol::Ip6(v6) => {
                if ip.is_some() && idx.is_some() {
                    return None;
                }
                ip = Some(IpAddr::V6(*v6));
            }
            Protocol::Tcp(_) | Protocol::Udp(_) => {
                idx = Some(i);
                break;
            }
            // Any other component before the transport means the prefix is
            // not thin-waist: thin-waist allows only IP4/IP6/TCP/UDP.
            _ => return None,
        }
    }
    let ip = ip?;
    let idx = idx?;
    let (proto, port) = match protos[idx] {
        Protocol::Tcp(port) => (TransportProto::Tcp, port),
        Protocol::Udp(port) => (TransportProto::Udp, port),
        _ => unreachable!("idx points at a transport"),
    };
    Some((ip, proto, port, protos[idx + 1..].to_vec()))
}

/// The listen filter as a pure function: an address contributes a mapping
/// only if the component before `/tcp` or `/udp` is an IP whose
/// `IsGlobalUnicast() || IsUnspecified()` holds.
///
/// Global unicast here means true for everything not unspecified, loopback,
/// multicast, link-local, or broadcast.
fn is_global_unicast_or_unspecified(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified() || is_global_unicast_v4(v4),
        IpAddr::V6(v6) => v6.is_unspecified() || is_global_unicast_v6(v6),
    }
}

fn is_global_unicast_v4(ip: std::net::Ipv4Addr) -> bool {
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_broadcast()
        // 169.254.0.0/16
        || (ip.octets()[0] == 169 && ip.octets()[1] == 254))
}

fn is_global_unicast_v6(ip: std::net::Ipv6Addr) -> bool {
    let seg = ip.segments();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // fe80::/10
        || (seg[0] & 0xffc0) == 0xfe80)
}

/// Parse one listen address into the `(protocol, port)` pair to map, or
/// `None` when the address does not contribute one.
///
/// Unlike [`split_transport`] this does **not** go through the thin-waist
/// test: the first component is read and only `IP6`/`IP4` are accepted, so
/// `/ip6zone/<z>/ip6/...` is skipped while `get_mapping` accepts it. The two
/// call sites genuinely differ and the split here keeps them apart.
fn entry_from_multiaddr(maddr: &Multiaddr) -> Option<Entry> {
    use libp2p::multiaddr::Protocol;
    let mut it = maddr.iter();
    let ip = match it.next()? {
        Protocol::Ip4(v4) => IpAddr::V4(v4),
        Protocol::Ip6(v6) => IpAddr::V6(v6),
        // Only an `IP6`/`IP4` first component is accepted.
        _ => return None,
    };
    // Only bother if we're listening on a unicast / unspecified IP.
    if !is_global_unicast_or_unspecified(ip) {
        return None;
    }
    let (proto, port) = match it.next()? {
        Protocol::Tcp(port) => (TransportProto::Tcp, port),
        Protocol::Udp(port) => (TransportProto::Udp, port),
        _ => return None,
    };
    let protocol = match proto {
        TransportProto::Tcp => "tcp",
        TransportProto::Udp => "udp",
    };
    Some(Entry {
        protocol: protocol.to_string(),
        port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn entry_extraction_matches_expected() {
        // Table mirrors the listen filter: only thin-waist addresses whose
        // IP is global unicast or unspecified produce an entry.
        struct Case {
            addr: &'static str,
            want: Option<(&'static str, u16)>,
        }
        let cases = vec![
            // unspecified IPv4: mapped
            Case {
                addr: "/ip4/0.0.0.0/tcp/4001",
                want: Some(("tcp", 4001)),
            },
            Case {
                addr: "/ip4/0.0.0.0/udp/4001/quic-v1",
                want: Some(("udp", 4001)),
            },
            // unspecified IPv6: mapped
            Case {
                addr: "/ip6/::/tcp/4001",
                want: Some(("tcp", 4001)),
            },
            Case {
                addr: "/ip6/::/udp/4001/quic-v1",
                want: Some(("udp", 4001)),
            },
            // private but unicast: mapped (the port is mapped, not the IP)
            Case {
                addr: "/ip4/192.168.1.10/tcp/4001",
                want: Some(("tcp", 4001)),
            },
            Case {
                addr: "/ip4/10.0.0.5/udp/9000/quic-v1",
                want: Some(("udp", 9000)),
            },
            // loopback / link-local / multicast / broadcast: not mapped
            Case {
                addr: "/ip4/127.0.0.1/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip4/169.254.1.2/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip4/224.0.0.1/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip4/255.255.255.255/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip6/::1/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip6/fe80::1/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip6/ff02::1/tcp/4001",
                want: None,
            },
            // non-thin-waist: not mapped
            Case {
                addr: "/dns4/example.com/tcp/4001",
                want: None,
            },
            Case {
                addr: "/ip4/192.168.1.10/tcp/4001/ws",
                want: Some(("tcp", 4001)),
            },
            Case {
                addr: "/unix/a.sock",
                want: None,
            },
            // a p2p-circuit reservation appends `/p2p/...` after the
            // transport, which does not affect the entry
            Case {
                addr: "/ip4/1.2.3.4/tcp/4001/p2p/QmcgpsyWgH8Y8ajJz1Cu72KnS5uo2Aa2LpzU7kinSupNKC",
                want: Some(("tcp", 4001)),
            },
        ];
        for c in cases {
            let got = entry_from_multiaddr(&ma(c.addr)).map(|e| {
                // Leak the protocol string into a &'static str for comparison.
                match e.protocol.as_str() {
                    "tcp" => ("tcp", e.port),
                    "udp" => ("udp", e.port),
                    _ => unreachable!(),
                }
            });
            if got != c.want {
                // p2p suffix is *after* the transport, so the entry is the
                // same transport pair.
                assert_eq!(got, c.want, "addr={}", c.addr);
            }
        }
    }

    #[test]
    fn split_transport_rejects_non_thin_waist_prefixes() {
        assert!(split_transport(&ma("/dns4/x/tcp/1")).is_none());
        assert!(split_transport(&ma("/ip4/1.2.3.4/udp/1/quic-v1")).is_some());
        assert!(split_transport(&ma("/ip6/::/udp/1/quic-v1")).is_some());
        assert!(split_transport(&ma("/ip4/1.2.3.4")).is_none());
    }

    // `get_mapping` accepts a zone-prefixed IPv6 address because the
    // thin-waist test strips the zone; `entry_from_multiaddr` does not,
    // because it switches on the first component's protocol and `IP6ZONE`
    // falls into the default arm.
    #[test]
    fn ip6zone_is_thin_waist_only_for_mapping() {
        let a = ma("/ip6zone/eth0/ip6/fe80::1/tcp/4001");
        let (ip, proto, port, rest) = split_transport(&a).expect("IsThinWaist strips the zone");
        assert_eq!(ip, "fe80::1".parse::<IpAddr>().unwrap());
        assert_eq!((proto, port), (TransportProto::Tcp, 4001));
        assert!(rest.is_empty());

        assert!(
            entry_from_multiaddr(&a).is_none(),
            "doSync reads the first component"
        );

        // A zone not followed by IPv6 is rejected by the thin-waist test.
        assert!(split_transport(&ma("/ip6zone/eth0/ip4/1.2.3.4/tcp/4001")).is_none());
        assert!(split_transport(&ma("/ip6zone/eth0")).is_none());
    }

    #[test]
    fn global_unicast_matches_expected() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        let v4 = |s: &str| IpAddr::V4(s.parse::<Ipv4Addr>().unwrap());
        let v6 = |s: &str| IpAddr::V6(s.parse::<Ipv6Addr>().unwrap());
        for (ip, want) in [
            (v4("0.0.0.0"), true),
            (v4("10.1.2.3"), true),
            (v4("192.168.1.1"), true),
            (v4("172.16.0.1"), true),
            (v4("100.64.0.1"), true),
            (v4("127.0.0.1"), false),
            (v4("169.254.1.1"), false),
            (v4("224.0.0.1"), false),
            (v4("255.255.255.255"), false),
            (v6("::"), true),
            (v6("2001:db8::1"), true),
            (v6("fd00::1"), true),
            (v6("::1"), false),
            (v6("fe80::1"), false),
            (v6("ff02::1"), false),
        ] {
            assert_eq!(is_global_unicast_or_unspecified(ip), want, "{ip}");
        }
    }
}
