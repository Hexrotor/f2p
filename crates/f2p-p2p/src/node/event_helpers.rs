//! Event-side helpers: peerstore bookkeeping, the lookup check, and the
//! address/tracker/NAT refreshes that do not need the whole event arm.

use libp2p::{
    Swarm,
    kad::{self, QueryResult},
};

use crate::{
    autorelay,
    behaviour::Behaviour,
    dht::{self, bootstrap::routing_table_size},
    node::{State, is_any_relayed, strip_p2p},
};

/// Writes one address into the node's peerstore and mirrors it into the
/// behaviour's `address_cache`, which is the store the answering side reads.
///
/// There is **one** logical peerstore: identify, dial, address addition and
/// lookup responses all write it, and the FIND_PEER / GET_VALUE handlers
/// answer from it. The node splits the store in two, so every write has to
/// reach both halves or a peer whose address we only learned from identify
/// would be advertised without any address.
pub(crate) fn record_peer_addr(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    peer: libp2p::PeerId,
    addr: &libp2p::Multiaddr,
) {
    record_peer_addr_with_ttl(swarm, state, peer, addr, None);
}

/// Writes one address with a per-address TTL.
///
/// `ttl == None` is the permanent TTL. An existing entry keeps its slot but
/// its expiry is replaced, because adding an address overwrites the TTL of
/// every address it is given. Expired entries are pruned while the slot is
/// held, the write-side half of lazy expiry.
pub(crate) fn record_peer_addr_with_ttl(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    peer: libp2p::PeerId,
    addr: &libp2p::Multiaddr,
    ttl: Option<std::time::Duration>,
) {
    let addr = strip_p2p(addr);
    let now = tokio::time::Instant::now();
    let expires_at = ttl.map(|d| now + d);
    let entries = state.peerstore.entry(peer).or_default();
    entries.retain(|e| e.expires_at.is_none_or(|t| t > now));
    if let Some(existing) = entries.iter_mut().find(|e| e.addr == addr) {
        existing.expires_at = expires_at;
    } else {
        entries.push(crate::node::AddrEntry {
            addr: addr.clone(),
            expires_at,
        });
    }
    swarm.behaviour_mut().kad.cache_address(&peer, addr);
}

/// The lookup-check verdict, shared by the two callers that run it:
/// `peer_found` admission and the liveness sweep.
///
/// The check queries the peer for its own closest peers. The answer fails if
/// the request errored, or if it succeeded with no closer peers while the
/// local table already holds a bucket's worth of peers; a small table has
/// nothing to return, and that must not count against the peer.
///
/// The `Answered`/`Failed` split carries the request error: a fixed-peer query
/// also "finishes" when the request failed, so zero successes is exactly a
/// failed request. The empty-answer case is rejected only once the local table
/// holds a bucket's worth of peers.
pub(crate) fn lookup_check_passed(
    answered: bool,
    closer_peers: usize,
    table_size: usize,
    bucket_size: usize,
) -> bool {
    answered && (closer_peers > 0 || table_size < bucket_size)
}

/// When the host's local address set changed, the reachability tracker is
/// told, and it re-derives which addresses it tracks.
///
/// The current set is compared against the previous one and the tracker is
/// only updated on a change; the same comparison is kept here so a listener
/// event that did not change the resolved set does not restart a probe round.
pub(crate) fn sync_tracker_addrs(swarm: &Swarm<Behaviour>, state: &mut State) {
    if state.confirmed.is_none() {
        return;
    }
    // The tracker handle is installed by the builder after the actor starts,
    // so a pass that finds no handle must **not** record the set as delivered
    // — otherwise the first real sync after installation would see "no
    // change" and the tracker would never learn any address until something
    // moved.
    let tracker = state
        .tracker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(tracker) = tracker else {
        return;
    };
    let local = crate::node::current_local_addrs(swarm, state);
    let mut prev = std::mem::take(&mut state.local_addrs_last);
    prev.sort();
    prev.dedup();
    let mut curr = local.clone();
    curr.sort();
    curr.dedup();
    if prev == curr {
        state.local_addrs_last = curr;
        return;
    }
    state.local_addrs_last = curr;
    // Feed the tracker the new set.
    tracker.update_addrs(local);
}

/// Hand the current listen set to the NAT task when a listener opens or
/// closes.
///
/// The task walks the listen addresses itself, so what crosses the boundary is
/// the set, never the one address that changed.
pub(crate) fn nat_sync(swarm: &mut Swarm<Behaviour>, state: &State) {
    let Some(nat) = state.nat.as_ref() else {
        return;
    };
    let listen: Vec<libp2p::Multiaddr> = swarm.listeners().cloned().collect();
    let _ = nat.tx.try_send(crate::nat::task::NatInput::Sync(listen));
}

pub(crate) fn lookup_check_verdict(swarm: &mut Swarm<Behaviour>, result: &QueryResult) -> bool {
    let (answered, closer_peers) = match result {
        QueryResult::LookupCheck(kad::LookupCheckResult::Answered { closer_peers }) => {
            (true, *closer_peers)
        }
        _ => (false, 0),
    };
    lookup_check_passed(
        answered,
        closer_peers,
        routing_table_size(swarm),
        swarm.behaviour().kad.bucket_size(),
    )
}

/// Reachability transition: the stored reachability, the DHT mode, the relay
/// finder, and the AutoNAT service switch.
pub(crate) fn on_reachability_changed(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    new: libp2p::autonat::NatStatus,
) {
    use libp2p::kad;
    let public = new.is_public();
    // The last reachability is stored here and read by the dialable-address
    // computation for the v1-only branch.
    state.host_reachability = match new {
        libp2p::autonat::NatStatus::Public(_) => crate::autonat_v2::Reachability::Public,
        libp2p::autonat::NatStatus::Private => crate::autonat_v2::Reachability::Private,
        libp2p::autonat::NatStatus::Unknown => crate::autonat_v2::Reachability::Unknown,
    };
    if state.dht_auto {
        // Private and Unknown -> client, Public -> server.
        let mode = if public {
            kad::Mode::Server
        } else {
            kad::Mode::Client
        };
        swarm.behaviour_mut().kad.set_mode(Some(mode));
    }
    if let Some(ar) = state.autorelay.as_mut() {
        ar.set_public(public);
    }
    // The observation service switch: Public and Unknown enable the service,
    // Private disables it. This branch only runs when the status actually
    // flipped, and `StatusChanged` is emitted on exactly those transitions.
    if let Some(tx) = state.nat_enabled.as_ref() {
        let enable = !matches!(new, libp2p::autonat::NatStatus::Private);
        let _ = tx.try_send(enable);
    }
}

/// The identify-event handler plus the AutoNAT peer-update and AutoRelay
/// new-node hooks that run on the same identify event.
pub(crate) fn on_peer_identified(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    peer_id: libp2p::PeerId,
    info: libp2p::identify::Info,
) {
    // Reached from peer-identification and protocols-updated events: a peer
    // that speaks the DHT protocol starts a `peer_found` probe; one that does
    // not is dropped.
    //
    // `peer_found` does **not** insert the peer: it only starts a FIND_NODE
    // probe for the peer's own ID, and the peer enters the routing table only
    // once that probe answers. Inserting straight from identify — what this
    // did before — admits a peer that merely *claims* the DHT protocol. Only
    // the peerstore takes the addresses here.
    let dht_protocols = swarm.behaviour().kad.protocol_names().to_vec();
    let speaks_dht = info.protocols.iter().any(|p| dht_protocols.contains(p));

    for a in &info.listen_addrs {
        super::event_helpers::record_peer_addr(swarm, state, peer_id, a);
    }

    if speaks_dht {
        state.dht_peers.insert(peer_id);
        if let Some(peer) = dht::peer_found(swarm, state, peer_id) {
            dht::start_lookup_check(swarm, state, peer);
        }
    } else {
        // A peer that no longer advertises the DHT protocol is evicted from
        // the table. It is free to be probed again if it re-advertises the
        // protocol.
        //
        // `dht_peers` tracks the protocol claim, not table membership,
        // and must drop it either way; the connmgr release rides on
        // `kad::Event::PeerRemoved`, which `remove_peer` emits only for
        // a peer that was really in the table.
        state.dht_peers.remove(&peer_id);
        swarm.behaviour_mut().kad.remove_peer(&peer_id);
    }

    // The AutoNAT peer update runs on identification, protocols-updated and
    // connectedness-changed events. All three reduce to one question: does
    // the peerstore still show `DialProtocol` **and** is the peer `Connected`?
    // identify's protocol list is the peerstore half here, and `Connectedness
    // == Connected` (at least one non-relayed connection) the network half.
    if let Some(an) = state.autonat_v2.as_ref() {
        let supports = info
            .protocols
            .iter()
            .any(|p| p.as_ref() == crate::autonat_v2::DIAL_PROTOCOL);
        if supports {
            state.autonat_servers.insert(peer_id);
        } else {
            state.autonat_servers.remove(&peer_id);
        }
        an.update_peer(
            peer_id,
            supports && crate::node::is_fully_connected(&state.conns, peer_id),
        );
    }

    // A peer that speaks circuit v2 becomes a relay candidate. The address
    // list is the peerstore's, which is where the relay finder reads it.
    // Compute before borrowing `autorelay`: `live_peer_addrs` borrows all
    // of `state`, which would conflict with the mutable field borrow.
    let peer_addrs = state.live_peer_addrs(&peer_id);
    if let Some(ar) = state.autorelay.as_mut() {
        let speaks_v2 = autorelay::speaks_relay_v2(&info.protocols);
        // A candidate that has *any* relayed connection is rejected — one
        // direct connection does not redeem a peer that is also reached over a
        // circuit.
        let relayed = is_any_relayed(&state.conns, peer_id);
        ar.on_peer_identified(peer_id, peer_addrs, speaks_v2, relayed);
    }
}
