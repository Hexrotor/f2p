//! Normalisation and consistency checking for addresses: verify that the
//! address the server says it dialled is the address we asked about.

use libp2p::{Multiaddr, multiaddr::Protocol};

/// Normalise an address for comparison: strip trailing `/p2p` and
/// `/certhash` components, rewrite `/wss` as `/tls/ws`, and remove `/sni`.
pub(crate) fn normalize_multiaddr(addr: &Multiaddr) -> Multiaddr {
    let addr = remove_trailing(addr, |p| matches!(p, Protocol::P2p(_)));
    let addr = remove_trailing(&addr, |p| matches!(p, Protocol::Certhash(_)));
    // /wss => /tls/ws
    let mut out = Multiaddr::empty();
    let mut replaced = false;
    for p in addr.iter() {
        if !replaced && matches!(p, Protocol::Wss(_)) {
            out.push(Protocol::Tls);
            out.push(Protocol::Ws(std::borrow::Cow::Borrowed("/")));
            replaced = true;
        } else {
            out.push(p);
        }
    }
    // remove the sni component
    let mut sni_free = Multiaddr::empty();
    let mut removed = false;
    for p in out.iter() {
        if !removed && matches!(p, Protocol::Sni(_)) {
            removed = true;
        } else {
            sni_free.push(p);
        }
    }
    sni_free
}

fn remove_trailing(addr: &Multiaddr, is: impl Fn(&Protocol<'_>) -> bool) -> Multiaddr {
    let protos: Vec<Protocol<'_>> = addr.iter().collect();
    let keep = protos.iter().rposition(|p| !is(p)).map_or(0, |i| i + 1);
    let mut out = Multiaddr::empty();
    for p in &protos[..keep] {
        out.push(p.clone());
    }
    out
}

/// The multiaddr protocol codes compared by `are_addrs_consistent` — the
/// component *code*, not its value. The `/ws`-with-path pseudo-code 4770 is
/// deliberately folded into 477 because a plain `/ws` reports the same code.
fn code_of(p: &Protocol<'_>) -> u32 {
    use libp2p::multiaddr::Protocol::*;
    match p {
        Ip4(_) => 4,
        Tcp(_) => 6,
        Dccp(_) => 33,
        Ip6(_) => 41,
        Ip6zone(_) => 42,
        Ipcidr(_) => 43,
        Dns(_) => 53,
        Dns4(_) => 54,
        Dns6(_) => 55,
        Dnsaddr(_) => 56,
        Sctp(_) => 132,
        Udp(_) => 273,
        P2pWebRtcStar => 275,
        P2pWebRtcDirect => 276,
        P2pStardust => 277,
        WebRTCDirect => 280,
        WebRTC => 281,
        P2pCircuit => 290,
        Udt => 301,
        Utp => 302,
        Unix(_) => 400,
        P2p(_) => 421,
        Https => 443,
        Onion(_, _) => 444,
        Onion3(_) => 445,
        Garlic64(_) => 446,
        Garlic32(_) => 447,
        Tls => 448,
        Sni(_) => 449,
        Noise => 454,
        Quic => 460,
        QuicV1 => 461,
        WebTransport => 465,
        Certhash(_) => 466,
        Ws(_) => 477,
        Wss(_) => 478,
        P2pWebSocketStar => 479,
        Http => 480,
        HttpPath(_) => 481,
        Memory(_) => 777,
        // `Protocol` is `#[non_exhaustive]`; any variant added upstream with
        // no assigned code must not compare equal to a known one.
        _ => 0,
    }
}

/// Check that the connection's local address and the dialled address
/// describe the same location.
pub(crate) fn are_addrs_consistent(conn_local_addr: &Multiaddr, dialed_addr: &Multiaddr) -> bool {
    if conn_local_addr.is_empty() || dialed_addr.is_empty() {
        return false;
    }
    let local = normalize_multiaddr(conn_local_addr);
    let external = normalize_multiaddr(dialed_addr);
    let local: Vec<Protocol<'_>> = local.iter().collect();
    let external: Vec<Protocol<'_>> = external.iter().collect();
    if local.len() != external.len() {
        return false;
    }
    for (i, (lp, ep)) in local.iter().zip(external.iter()).enumerate() {
        if i == 0 {
            // The first component may be a DNS name on the dialled side and
            // an IP on the connection side.
            match code_of(ep) {
                53 | 56 => {
                    // P_DNS, P_DNSADDR
                    if matches!(code_of(lp), 4 | 41) {
                        continue;
                    }
                    return false;
                }
                54 => {
                    // P_DNS4
                    if code_of(lp) == 4 {
                        continue;
                    }
                    return false;
                }
                55 => {
                    // P_DNS6
                    if code_of(lp) == 41 {
                        continue;
                    }
                    return false;
                }
                _ => {}
            }
        }
        if code_of(lp) != code_of(ep) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn normalize_matches_expected() {
        // trailing /p2p and /certhash are stripped; /wss becomes /tls/ws;
        // /sni is removed.
        assert_eq!(
            normalize_multiaddr(&ma(
                "/ip4/1.2.3.4/tcp/1/p2p/12D3KooWBt8r1emwzEvmvGvtd4vp3nTGBG23eCjr8MoqVASLRNbV"
            )),
            ma("/ip4/1.2.3.4/tcp/1")
        );
        assert_eq!(
            normalize_multiaddr(&ma("/dns/example.com/tls/sni/example.com/ws/p2p-circuit")),
            ma("/dns/example.com/tls/ws/p2p-circuit")
        );
        assert_eq!(
            normalize_multiaddr(&ma("/ip4/1.2.3.4/tcp/1/wss")),
            ma("/ip4/1.2.3.4/tcp/1/tls/ws")
        );
    }

    #[test]
    fn addr_consistency_matches_expected() {
        // The consistency table below, in this order.
        let cases = [
            ("/ip4/192.168.0.1/tcp/12345", "/ip4/1.2.3.4/tcp/23232", true),
            ("/ip6/1::1/tcp/12345", "/ip4/1.2.3.4/tcp/23232", false),
            (
                "/ip4/192.168.0.1/tcp/12345",
                "/ip4/1.2.3.4/udp/23232/quic-v1",
                false,
            ),
            (
                "/ip4/192.168.0.1/udp/12345/quic-v1",
                "/ip4/1.2.3.4/udp/123/quic-v1/webtransport",
                false,
            ),
            (
                "/ip4/192.168.0.1/udp/12345/quic-v1/webtransport",
                "/ip4/1.2.3.4/udp/123/quic-v1/webtransport/certhash/uEgNmb28",
                true,
            ),
            (
                "/dns/lib.p2p/udp/12345/quic-v1",
                "/ip6/1::1/udp/123/quic-v1",
                false,
            ),
            (
                "/dns6/lib.p2p/udp/12345/quic-v1",
                "/ip4/1.2.3.4/udp/123/quic-v1",
                false,
            ),
            ("/ip4/1.2.3.4/tcp/1/tls/ws", "/dns/lib.p2p/tcp/1/wss", true),
            (
                "/ip4/1.2.3.4/tcp/1/wss",
                "/ip4/1.2.3.4/tcp/1/tls/sni/abc.xyz/ws",
                true,
            ),
            (
                "/p2p/QmYo41GybvrXk8y8Xnm1P7pfA4YEXCpfnLyzgRPnNbG35e",
                "/p2p/QmYo41GybvrXk8y8Xnm1P7pfA4YEXCpfnLyzgRPnNbG35e",
                true,
            ),
        ];
        for (local, dial, want) in cases {
            assert_eq!(
                are_addrs_consistent(&ma(local), &ma(dial)),
                want,
                "local {local} dial {dial}"
            );
        }
        // A domain address matches an IP connection address at the first
        // component; anything else must match exactly.
        assert!(are_addrs_consistent(
            &ma("/ip4/1.2.3.4/tcp/4001"),
            &ma("/dns4/example.com/tcp/4001")
        ));
        assert!(are_addrs_consistent(
            &ma("/ip6/::1/tcp/4001"),
            &ma("/dnsaddr/example.com/tcp/4001")
        ));
        // Protocol lists of different length never match.
        assert!(!are_addrs_consistent(
            &ma("/ip4/1.2.3.4/tcp/4001"),
            &ma("/ip4/1.2.3.4/tcp/4001/quic-v1")
        ));
        // A DNS name where the connection saw an IP is fine for DNS4, but not
        // backwards (the switch is on the *dialled* first component).
        assert!(!are_addrs_consistent(
            &ma("/dns4/example.com/tcp/4001"),
            &ma("/ip4/1.2.3.4/tcp/4001")
        ));
        // Empty never matches.
        assert!(!are_addrs_consistent(
            &Multiaddr::empty(),
            &ma("/ip4/1.2.3.4/tcp/4001")
        ));
        // Protocol codes must be distinct: `/p2p-websocket-star` (479) and
        // `/p2p-circuit` (290) are different components.
        assert!(!are_addrs_consistent(
            &ma("/ip4/1.2.3.4/tcp/4001/p2p-websocket-star"),
            &ma("/ip4/1.2.3.4/tcp/4001/p2p-circuit")
        ));
        // `/sctp` (132) and `/udp` (273) must not compare equal.
        assert!(!are_addrs_consistent(
            &ma("/ip4/1.2.3.4/sctp/4001"),
            &ma("/ip4/1.2.3.4/udp/4001")
        ));
    }

    #[test]
    fn normalize_strips_trailing_certhash_as_expected() {
        // Trailing `/certhash` components are stripped by normalisation.
        assert_eq!(
            normalize_multiaddr(&ma(
                "/ip4/1.2.3.4/udp/9999/quic-v1/webtransport/certhash/uEgNmb28"
            )),
            ma("/ip4/1.2.3.4/udp/9999/quic-v1/webtransport")
        );
    }
}
