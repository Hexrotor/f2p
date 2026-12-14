//! Routing-table readers: table size and peer ids, as the actor's code needs
//! them.

use libp2p::{PeerId, Swarm};

use crate::behaviour::Behaviour;

pub(crate) fn routing_table_size(swarm: &mut Swarm<Behaviour>) -> usize {
    swarm
        .behaviour_mut()
        .kad
        .kbuckets()
        .map(|b| b.num_entries())
        .sum()
}

pub(crate) fn routing_table_peer_ids(swarm: &mut Swarm<Behaviour>) -> Vec<PeerId> {
    let mut out = Vec::new();
    for bucket in swarm.behaviour_mut().kad.kbuckets() {
        for entry in bucket.iter() {
            out.push(*entry.node.key.preimage());
        }
    }
    out
}
