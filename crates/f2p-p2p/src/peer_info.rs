//! Peer address info: a peer id plus the addresses known for it.

use libp2p::{Multiaddr, PeerId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: PeerId,
    pub addrs: Vec<Multiaddr>,
}

impl PeerInfo {
    pub fn new(peer_id: PeerId, addrs: Vec<Multiaddr>) -> Self {
        Self { peer_id, addrs }
    }

    pub fn is_empty(&self) -> bool {
        self.addrs.is_empty()
    }
}
