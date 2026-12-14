//! Connection predicates and address normalisation shared by the actor.

use std::collections::HashMap;

use libp2p::{Multiaddr, PeerId};

use super::ConnRecord;

/// The three-state view of a peer's live connections.
///
/// A deprecated "can connect" / "cannot connect" distinction is never produced
/// by a live connection set, so it is not represented here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Connectedness {
    /// No live connection to the peer.
    NotConnected,
    /// At least one connection that is not `Limited`.
    Connected,
    /// Every live connection is `Limited`.
    Limited,
}

/// The connectedness rule:
///
/// - any non-limited live connection makes the peer `Connected`;
/// - otherwise, any limited connection makes it `Limited`;
/// - otherwise it is `NotConnected`.
///
/// The three states are mutually exclusive and exhaustive, which is why this is
/// one function rather than two independent predicates: a relay-only predicate
/// and a fully-connected predicate cannot distinguish `NotConnected` from
/// `Limited`.
pub(crate) fn connectedness(
    conns: &HashMap<libp2p::swarm::ConnectionId, ConnRecord>,
    peer: PeerId,
) -> Connectedness {
    let mut have_limited = false;
    for record in conns.values() {
        if record.peer != peer {
            continue;
        }
        if record.relayed {
            have_limited = true;
        } else {
            return Connectedness::Connected;
        }
    }
    if have_limited {
        Connectedness::Limited
    } else {
        Connectedness::NotConnected
    }
}

/// Whether the peer has at least one non-relayed live connection.
pub(crate) fn is_fully_connected(
    conns: &HashMap<libp2p::swarm::ConnectionId, ConnRecord>,
    peer: PeerId,
) -> bool {
    connectedness(conns, peer) == Connectedness::Connected
}

/// Whether **any** connection to the peer is relayed.
///
/// A relay candidate is rejected as soon as one of its connections has a relay
/// address, which is stricter than the relay-only predicate: a peer reached
/// both directly and over a circuit is not a public node. Zero connections is
/// `false`.
pub(crate) fn is_any_relayed(
    conns: &HashMap<libp2p::swarm::ConnectionId, ConnRecord>,
    peer: PeerId,
) -> bool {
    conns
        .values()
        .any(|record| record.peer == peer && record.relayed)
}

/// The addresses `peer` advertises that it also has a live connection on.
///
/// These are prepended to the peerstore's list in the routing-table snapshot,
/// so the per-peer address cap cannot cut them: a connection's address is known
/// to work, while the peerstore's list may open with an address the peer no
/// longer listens on.
pub(crate) fn connected_addrs(
    conns: &HashMap<libp2p::swarm::ConnectionId, ConnRecord>,
    peer: PeerId,
    advertised: &[Multiaddr],
) -> Vec<Multiaddr> {
    conns
        .values()
        .filter(|record| record.peer == peer)
        .map(|record| &record.remote)
        .filter(|a| advertised.contains(a))
        .cloned()
        .collect()
}

/// Strip a trailing `/p2p/<peer>` component.
///
/// The same address reaches the actor in both forms: the swarm reports a dialer
/// address without `/p2p` in some paths and with it in others, while identify
/// reports plain listen addresses. Comparing raw multiaddrs stored both copies
/// and made `peer_addrs` return duplicates, so every address is normalised
/// before it enters the peerstore.
pub(crate) fn strip_p2p(addr: &Multiaddr) -> Multiaddr {
    if matches!(
        addr.iter().last(),
        Some(libp2p::multiaddr::Protocol::P2p(_))
    ) {
        let mut trimmed = addr.clone();
        trimmed.pop();
        trimmed
    } else {
        addr.clone()
    }
}
