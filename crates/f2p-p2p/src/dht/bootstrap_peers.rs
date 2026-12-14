//! Default public DHT bootstrap peers.
//!
//! These nodes seed the Kademlia DHT through `Node::add_address` and
//! `Node::bootstrap`. They are not AutoRelay candidates: relay peers are
//! discovered through DHT lookups and identify, and a bootstrap peer is only
//! used for relay selection if explicitly added with `Node::add_relay_seed`.
//!
//! The list is multiaddrs, not resolved addresses — `/dnsaddr/...` entries
//! are resolved by the transport at dial time — so this is a pure data table
//! with no I/O.

use libp2p::Multiaddr;

use crate::peer_info::PeerInfo;

/// Default public bootstrap peer multiaddrs, in a fixed order.
pub const DEFAULT_BOOTSTRAP_PEER_ADDRS: &[&str] = &[
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmbLHAnMoJPWSCR5Zhtx6BHJX9KiKNN6tpvbUcqanj75Nb",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmcZf59bWwK5XFi76CZX8cbJ4BhTzzA3gU1ZjYZcYW3dwt",
    "/ip4/104.131.131.82/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ", // mars.i.ipfs.io
];

/// Each configured address split into its peer id and the remaining address.
///
/// An entry whose peer component is missing or malformed is skipped; the
/// constant table above is valid, so the skip is unreachable here, but the
/// `filter_map` keeps the shape for a caller that swaps the table.
pub fn default_bootstrap_peers() -> Vec<PeerInfo> {
    DEFAULT_BOOTSTRAP_PEER_ADDRS
        .iter()
        .filter_map(|s| {
            let addr: Multiaddr = s.parse().ok()?;
            // Split the address on its `/p2p/<id>` component.
            let peer_id = addr.iter().find_map(|p| match p {
                libp2p::multiaddr::Protocol::P2p(id) => Some(id),
                _ => None,
            })?;
            Some(PeerInfo::new(peer_id, vec![addr]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bootstrap_peers_match_expected() {
        let peers = default_bootstrap_peers();
        // All five entries are present.
        assert_eq!(peers.len(), 5);
        // The four dnsaddr entries share one host; mars.i.ipfs.io is the ip4
        // one. The order is fixed.
        assert!(peers[..4].iter().all(|p| {
            p.addrs[0]
                .to_string()
                .starts_with("/dnsaddr/bootstrap.libp2p.io/")
        }));
        assert_eq!(
            peers[4].addrs[0].to_string(),
            "/ip4/104.131.131.82/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ"
        );
        // The full address is kept, peer component and all, so it still
        // contains the peer id.
        assert!(
            peers
                .iter()
                .all(|p| p.addrs[0].to_string().contains(&p.peer_id.to_string()))
        );
        // The expected ids, in the same order as the table.
        let want = [
            "QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
            "QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
            "QmbLHAnMoJPWSCR5Zhtx6BHJX9KiKNN6tpvbUcqanj75Nb",
            "QmcZf59bWwK5XFi76CZX8cbJ4BhTzzA3gU1ZjYZcYW3dwt",
            "QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ",
        ];
        for (i, p) in peers.iter().enumerate() {
            assert_eq!(p.peer_id.to_string(), want[i], "entry {i}");
        }
    }
}
