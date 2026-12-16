//! The `SwarmEvent` arm of the actor loop: what the network reports.

mod query;

use libp2p::{
    PeerId, Swarm, autonat, dcutr, identify,
    kad::{self, QueryId},
    relay,
    swarm::SwarmEvent,
};

use crate::{
    autorelay::AUTORELAY_TAG,
    behaviour::{Behaviour, BehaviourEvent},
    dht::{bootstrap::seed_dial_outcome, refresh},
    node::{ConnRecord, PendingQuery, State, strip_p2p},
};

// The routing-table freeze timeout lives in
// `crate::dht::refresh::RT_FREEZE_TIMEOUT`, where the refresh pass's
// completion arms it.

/// How long a relay limit may wait for its circuit connection before it is
/// treated as abandoned. Circuit upgrades normally complete within a second.
const PENDING_RELAY_LIMIT_TTL: std::time::Duration = std::time::Duration::from_secs(15);

fn purge_pending_relay_limits(state: &mut State) {
    let now = tokio::time::Instant::now();
    state.pending_relay_limits.retain(|_, queue| {
        queue.retain(|entry| now.duration_since(entry.at) < PENDING_RELAY_LIMIT_TTL);
        !queue.is_empty()
    });
}

/// Attach a relay-negotiated limit to the circuit connection it belongs to.
///
/// The limit and the connection arrive on different events, and their order is
/// not guaranteed: the relay's reply (which carries the limit) and the upgrade
/// (which produces `ConnectionEstablished`) are independent.
///
/// A peer holds at most one relayed connection per direction at a time — a
/// second circuit to the same peer reuses or replaces the first — so
/// `(peer, direction)` identifies the target. If the connection is not up yet,
/// the limit is parked and the `ConnectionEstablished` arm claims it.
///
/// Returns the connection id when the connection was already present, so the
/// caller can log the circuit once its address is known.
fn pair_relay_limit(
    state: &mut State,
    peer: PeerId,
    direction: crate::conn_info::ConnDirection,
    limit: Option<super::state::RelayLimit>,
) -> Option<libp2p::swarm::ConnectionId> {
    purge_pending_relay_limits(state);
    let key = (peer, direction);
    let existing = state
        .conns
        .iter()
        .find(|(_, record)| record.peer == peer && record.relayed && record.direction == direction)
        .map(|(id, _)| *id);
    match existing {
        Some(id) => {
            // This circuit now owns the limit; drops any abandoned entry left
            // by an earlier failed attempt for the same peer and direction.
            state.pending_relay_limits.remove(&key);
            let record = state.conns.get_mut(&id).expect("looked up by id");
            record.limited = limit.is_some();
            record.limit = limit;
            Some(id)
        }
        None => {
            let queue = state.pending_relay_limits.entry(key).or_default();
            queue.push(super::state::PendingRelayLimit {
                limit,
                at: tokio::time::Instant::now(),
            });
            None
        }
    }
}

/// Log a relayed circuit once both its connection and limit are known, with
/// the circuit's own multiaddr rather than only a peer id.
fn log_relayed_connection(state: &State, connection_id: libp2p::swarm::ConnectionId) {
    let Some(record) = state.conns.get(&connection_id) else {
        return;
    };
    let direction = match record.direction {
        crate::conn_info::ConnDirection::Inbound => "inbound",
        crate::conn_info::ConnDirection::Outbound => "outbound",
    };
    let address = match record.direction {
        crate::conn_info::ConnDirection::Inbound => record.local.as_ref().unwrap_or(&record.remote),
        crate::conn_info::ConnDirection::Outbound => &record.remote,
    };
    tracing::debug!(
        peer = %crate::short_peer_id(&record.peer),
        connection_id = %connection_id,
        direction,
        address = %crate::redact_peer_addrs(&address.to_string()),
        limited = record.limited,
        "relay circuit established"
    );
}

/// Claim a parked relay limit for a connection that has just been established.
///
/// Only a relayed connection can carry one; a direct connection must not take a
/// limit that is waiting for a circuit to the same peer.
fn take_relay_limit(
    state: &mut State,
    peer: PeerId,
    direction: crate::conn_info::ConnDirection,
    relayed: bool,
) -> Option<Option<super::state::RelayLimit>> {
    if !relayed {
        return None;
    }
    purge_pending_relay_limits(state);
    let key = (peer, direction);
    let queue = state.pending_relay_limits.remove(&key)?;
    // A peer holds at most one relayed connection per direction, so the most
    // recent limit belongs to the connection being established; older entries
    // are leftovers from attempts that never completed.
    queue.last().map(|entry| entry.limit)
}

pub(crate) fn handle_event(
    swarm: &mut Swarm<Behaviour>,
    event: SwarmEvent<BehaviourEvent>,
    state: &mut State,
) {
    if !state.pending_relay_limits.is_empty() {
        purge_pending_relay_limits(state);
    }
    match event {
        SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
            id,
            result,
            step,
            ..
        })) => {
            query::on_outbound_query_progressed(swarm, state, id, result, step);
        }
        // The routing-table peer-removed hook fires for **every** way a peer
        // leaves the table: an explicit `RemovePeer`, a failed query, and also
        // a bucket eviction, which is observed through the same callback.
        // Without the eviction case the evicted peer keeps its `kbucket`
        // protect/tag forever: it is then no longer trimmable, and the next
        // liveness sweep sees a phantom table member.
        SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::RoutingUpdated {
            old_peer: Some(old),
            ..
        })) => {
            crate::dht::peer_removed_from_connmgr(state, &old);
        }
        SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::RoutingUpdated {
            old_peer: None,
            ..
        })) => {}
        // Every other removal — `remove_peer` from a failed liveness check, a
        // peer that stopped advertising the DHT protocol, a failed query —
        // reaches the node through this event.
        SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::PeerRemoved { peer })) => {
            crate::dht::peer_removed_from_connmgr(state, &peer);
            state.last_query_at.remove(&peer);
        }
        // The lookup stop condition needs the connection event; admission
        // itself is not driven from here. A successful connect writes the
        // peerstore only, and the table is fed by `peer_found`.
        SwarmEvent::ConnectionEstablished {
            peer_id,
            connection_id,
            endpoint,
            ..
        } => {
            tracing::trace!(
                peer = %crate::short_peer_id(&peer_id),
                connection_id = %connection_id,
                relayed = endpoint.is_relayed(),
                listener = endpoint.is_listener(),
                "connection established"
            );
            if let Some(dial) = state.pending_dials.remove(&connection_id) {
                // Every caller that joined the in-flight dial observes the
                // same result.
                let _ = dial.reply.send(Ok(()));
                for waiter in dial.waiters {
                    let _ = waiter.send(Ok(()));
                }
            }
            // Callers that joined a dial this actor did not start (the kad
            // behaviour's own `ToSwarm::Dial`) are resolved by the connection
            // itself. Waiters are keyed by the peer, so any success for the
            // peer completes every waiter.
            if let Some(waiters) = state.peer_dial_waiters.remove(&peer_id) {
                for waiter in waiters {
                    let _ = waiter.send(Ok(()));
                }
            }
            state.dial_addrs.remove(&connection_id);
            // A successful dial clears backoff: clients should call this after
            // a successful dial. The peer's whole entry is cleared, on every
            // address, because a working connection proves the peer is alive
            // regardless of which address it was reached on.
            state.dial_backoff.clear(peer_id);
            // Bootstrap seeds are dialled serially and stop at
            // `MAX_N_BOOTSTRAPPERS`; this is the event that lets the next one
            // start.
            seed_dial_outcome(swarm, state, connection_id, true);
            // A `find_peer` lookup terminates the moment the target becomes
            // connected. Fire it on the event that makes it true rather than on
            // a timer, so the lookup ends in the same poll cycle.
            let stop_ids: Vec<QueryId> = state
                .pending_queries
                .iter()
                .filter_map(|(id, q)| match q {
                    PendingQuery::ClosestPeers {
                        stop_peer: Some(target),
                        pinned: false,
                        ..
                    } if *target == peer_id => Some(*id),
                    _ => None,
                })
                .collect();
            for id in stop_ids {
                if let Some(PendingQuery::ClosestPeers { pinned, .. }) =
                    state.pending_queries.get_mut(&id)
                {
                    *pinned = true;
                }
                if let Some(mut q) = swarm.behaviour_mut().kad.query_mut(&id) {
                    q.finish();
                }
            }
            state
                .connected_since
                .entry(peer_id)
                .or_insert_with(tokio::time::Instant::now);
            // The connmgr notifee records every connection separately, keyed
            // by peer. The direction is `endpoint`'s: `Listener` means the peer
            // dialed us.
            state
                .peer_conns
                .entry(peer_id)
                .or_default()
                .push((connection_id, endpoint.is_listener()));
            // The consumers need different things from the endpoint.
            //
            // *Relay detection* (`is_relay_connection`) needs the connection's
            // own relay flag, not its remote address: for an inbound relayed
            // connection `get_remote_address()` is a bare `/p2p/<peer>`.
            //
            // *The peerstore / routing table* must only take the dialer
            // address. For `ConnectedPoint::Listener` `get_remote_address()` is
            // `send_back_addr`, the remote's ephemeral source port; storing
            // that would make every later dial and every FIND_NODE reply
            // advertise an unreachable `ip:54321`. A peer's address is never
            // learned from an inbound connection here; it waits for identify.
            //
            // *`ConnRecord.remote`* keeps the swarm's value untouched, because
            // it is the connection's remote multiaddr. Stripping it would turn
            // an inbound circuit's `send_back_addr` — a bare `/p2p/<peer>` —
            // into the **empty** multiaddr, and `ConnInfo::remote_addr` would
            // then report `""` where a real address is expected.
            let raw_remote = endpoint.get_remote_address().clone();
            let remote = strip_p2p(&raw_remote);
            // The record is created from the transport's own view — direction,
            // open time and, for a listener, the local address it accepted on.
            // The local address is what makes an inbound circuit identifiable:
            // its `send_back_addr` is a bare `/p2p/<peer>`, while the
            // listener's address carries `/p2p-circuit`.
            let is_listener = endpoint.is_listener();
            let direction = if is_listener {
                crate::conn_info::ConnDirection::Inbound
            } else {
                crate::conn_info::ConnDirection::Outbound
            };
            let local = match &endpoint {
                libp2p::core::ConnectedPoint::Listener { local_addr, .. } => {
                    Some(local_addr.clone())
                }
                libp2p::core::ConnectedPoint::Dialer { .. } => None,
            };
            state.conns.insert(
                connection_id,
                ConnRecord {
                    peer: peer_id,
                    relayed: endpoint.is_relayed(),
                    // Set when the relay's reply carried a limit. A parked
                    // limit for this circuit is claimed here; a direct
                    // connection never takes one.
                    limited: false,
                    limit: None,
                    direction,
                    remote: raw_remote,
                    local,
                    opened: std::time::SystemTime::now(),
                },
            );
            if endpoint.is_relayed()
                && let Some(parked) = take_relay_limit(state, peer_id, direction, true)
            {
                let record = state.conns.get_mut(&connection_id).expect("just inserted");
                record.limited = parked.is_some();
                record.limit = parked;
                log_relayed_connection(state, connection_id);
            }
            // A connection change updates the AutoNAT peer view.
            // `Connectedness` is `Connected` only when at least one connection
            // is **not** relayed, so record the connection first and then ask.
            if let Some(an) = state.autonat_v2.as_ref()
                && state.autonat_servers.contains(&peer_id)
            {
                an.update_peer(
                    peer_id,
                    crate::node::is_fully_connected(&state.conns, peer_id),
                );
            }
            if let libp2p::core::ConnectedPoint::Dialer { .. } = &endpoint {
                super::event_helpers::record_peer_addr(swarm, state, peer_id, &remote);
                // The peerstore only. A dial learns the peer's address but
                // admits it to the routing table solely through `peer_found`'s
                // lookup check. Calling `add_address` here would insert a peer
                // that never answered a DHT request.
            }
        }
        SwarmEvent::ConnectionClosed {
            peer_id,
            connection_id,
            ..
        } => {
            tracing::trace!(
                peer = %crate::short_peer_id(&peer_id),
                connection_id = %connection_id,
                "connection closed"
            );
            // Drop the connection record first: connectedness is computed from
            // the live set, and the AutoNATv2 check below reads it.
            state.conns.remove(&connection_id);
            if let Some(list) = state.peer_conns.get_mut(&peer_id) {
                list.retain(|(id, _)| *id != connection_id);
                if list.is_empty() {
                    state.peer_conns.remove(&peer_id);
                }
            }
            // A connection change updates the AutoNAT peer view: only a
            // **relayed** connection left means the peer is `Limited`, not
            // `Connected`, so it leaves the server set even though it is still
            // reachable.
            if let Some(an) = state.autonat_v2.as_ref()
                && !crate::node::is_fully_connected(&state.conns, peer_id)
            {
                an.update_peer(peer_id, false);
            }
            if !swarm.is_connected(&peer_id) {
                state.connected_since.remove(&peer_id);
                // Losing a relay drops the reservation and its advertised
                // address, and releases the connmgr protection that was taken
                // when the reservation was accepted.
                let was_relay = state
                    .autorelay
                    .as_mut()
                    .is_some_and(|ar| ar.on_relay_disconnected(peer_id));
                if was_relay && let Some(tags) = state.protected.get_mut(&peer_id) {
                    tags.remove(AUTORELAY_TAG);
                    if tags.is_empty() {
                        state.protected.remove(&peer_id);
                    }
                }
            }
        }
        SwarmEvent::OutgoingConnectionError {
            connection_id,
            peer_id,
            error,
            ..
        } => {
            // DCUtR's direct-connection attempts dial the same relayed peer
            // while the circuit stays up; log those failures at debug so the
            // per-address cause (timeout, handshake timeout, refused) is
            // visible without enabling the swarm crate's own debug logs.
            if let Some(p) = peer_id
                && state
                    .conns
                    .values()
                    .any(|record| record.peer == p && record.relayed)
            {
                tracing::debug!(
                    peer = %crate::short_peer_id(&p),
                    connection_id = %connection_id,
                    error = %crate::redact_peer_addrs(&error.to_string()),
                    "direct connection attempt to relayed peer failed"
                );
            }
            // A failed dial adds backoff for the addresses it carried, unless
            // a connection to the peer succeeded in the meantime. The swarm
            // reports one error per dial attempt, not per address, so every
            // address this dial carried earns a backoff entry.
            let dialed_addrs = state.dial_addrs.remove(&connection_id).unwrap_or_default();
            if let Some(p) = peer_id
                && !swarm.is_connected(&p)
            {
                for a in dialed_addrs {
                    state.dial_backoff.add_backoff(p, a);
                }
            }
            if let Some(dial) = state.pending_dials.remove(&connection_id) {
                let err = || crate::Error::Transport(crate::redact_peer_addrs(&error.to_string()));
                let _ = dial.reply.send(Err(err()));
                for waiter in dial.waiters {
                    let _ = waiter.send(Err(err()));
                }
            }
            // A waiter on a dial this actor did not start fails only once the
            // swarm reports no attempt for the peer remains. The dial worker
            // gives up on a peer after all its addresses are exhausted, and the
            // swarm answers a failed `ToSwarm::Dial` with this event, so an
            // error for the peer while nothing is still dialing is that moment.
            if let Some(p) = peer_id
                && !swarm.is_connected(&p)
                && let Some(waiters) = state.peer_dial_waiters.remove(&p)
            {
                for waiter in waiters {
                    let _ = waiter.send(Err(crate::Error::Transport(crate::redact_peer_addrs(
                        &error.to_string(),
                    ))));
                }
            }
            // A failed seed dial is skipped and the next one tried, so the
            // bootstrap sequence keeps moving.
            seed_dial_outcome(swarm, state, connection_id, false);
        }
        // A successful relay reservation surfaces as a `/p2p-circuit` listen
        // address on the listener AutoRelay started.
        SwarmEvent::NewListenAddr {
            listener_id,
            address,
        } => {
            // A new listen address changes the address set we advertise.
            // identify pushes the new address to peers we are connected to,
            // but the nodes closest to our ID may not be among them, and a
            // self lookup is the only way to reach them. Without it, a node
            // whose listen address changed (DHCP, roaming, a fresh relay
            // reservation) stays findable at the old address until the next
            // periodic refresh — up to a full refresh interval.
            //
            // `NewListenAddr` reports every address a listener starts serving,
            // including a circuit reservation accepted through the relay client
            // transport.
            refresh::request_refresh(state, false);

            // The listen set changed, so add the mappings for the new
            // `(protocol, port)` pairs. The NAT task reads the *whole* current
            // set, so the actor sends the set, not the address.
            super::event_helpers::nat_sync(swarm, state);
            // The reachability tracker re-reads the listen set when it changes.
            super::event_helpers::sync_tracker_addrs(swarm, state);
            // With an addrs factory installed, identify must advertise the
            // same set `host_addrs()` returns.
            super::refresh_advertised_addrs(swarm, state);

            if address
                .iter()
                .any(|p| matches!(p, libp2p::multiaddr::Protocol::P2pCircuit))
                && let Some(ar) = state.autorelay.as_mut()
                && let Some(peer) = ar.on_reserved(listener_id, address)
            {
                // The relay's connection is protected for as long as the
                // reservation is held; otherwise the conn manager would trim
                // the relay as a tag-less peer and drop the reservation with
                // it.
                state
                    .protected
                    .entry(peer)
                    .or_default()
                    .insert(AUTORELAY_TAG.to_string());
            }
        }
        // An address a listener stopped serving (interface down, DHCP move).
        // The listen set changed, so trigger the same re-sync here.
        SwarmEvent::ExpiredListenAddr { .. } => {
            super::event_helpers::nat_sync(swarm, state);
            // The listen-close half of the tracker update.
            super::event_helpers::sync_tracker_addrs(swarm, state);
            // With an addrs factory installed, identify must advertise the
            // same set `host_addrs()` returns.
            super::refresh_advertised_addrs(swarm, state);
        }
        // A refused reservation closes the listener, which is the only signal
        // the relay client emits.
        SwarmEvent::ListenerClosed {
            listener_id,
            reason,
            ..
        } => {
            // The removal half of the NAT sync drops the mappings whose port
            // no longer has a listener.
            super::event_helpers::nat_sync(swarm, state);
            // The listen-close half of the tracker update.
            super::event_helpers::sync_tracker_addrs(swarm, state);
            // With an addrs factory installed, identify must advertise the
            // same set `host_addrs()` returns.
            super::refresh_advertised_addrs(swarm, state);
            let refused = reason.is_err();
            let closed = state
                .autorelay
                .as_mut()
                .and_then(|ar| ar.on_listener_closed(listener_id, refused));
            match closed {
                Some(crate::autorelay::ClosedListener::Failed(peer)) => {
                    tracing::debug!(
                        relay = %crate::short_peer_id(&peer),
                        reason = %crate::redact_peer_addrs(&format!("{reason:?}")),
                        "relay reservation failed"
                    );
                }
                Some(crate::autorelay::ClosedListener::Removed(peer)) => {
                    tracing::debug!(
                        relay = %crate::short_peer_id(&peer),
                        reason = %crate::redact_peer_addrs(&format!("{reason:?}")),
                        "relay reservation ended"
                    );
                    if let Some(tags) = state.protected.get_mut(&peer) {
                        tags.remove(AUTORELAY_TAG);
                        if tags.is_empty() {
                            state.protected.remove(&peer);
                        }
                    }
                }
                None => {}
            }
        }
        SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received {
            peer_id,
            info,
            ..
        })) => super::event_helpers::on_peer_identified(swarm, state, peer_id, info),
        // NOT `Received`: the info of an `Event::Pushed` is our **own**
        // `build_info()`, raised when an identify push is sent, i.e. *our*
        // listen addresses pushed to the remote. Writing them under `peer_id`
        // would make `peer_addrs(peer)` return our own addresses and would
        // advertise them in the FIND_NODE replies we serve for that peer.
        SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Pushed { .. })) => {}
        // The relay client reports the limit it negotiated for an outbound
        // circuit. The limit arrives on this event and the connection on
        // `ConnectionEstablished`, so the two are paired.
        //
        // Either order is possible, so both sides stash: this arm pairs when
        // the connection already exists and otherwise parks the limit, which
        // the `ConnectionEstablished` arm consumes.
        SwarmEvent::Behaviour(BehaviourEvent::RelayClient(
            libp2p::relay::client::Event::OutboundCircuitEstablished {
                dst_peer_id, limit, ..
            },
        )) => {
            let limit = limit.map(|l| super::state::RelayLimit {
                duration: l.duration(),
                data_in_bytes: l.data_in_bytes(),
            });
            if let Some(id) = pair_relay_limit(
                state,
                dst_peer_id,
                crate::conn_info::ConnDirection::Outbound,
                limit,
            ) {
                log_relayed_connection(state, id);
            }
        }
        // An inbound circuit's limit arrives before its connection for the same
        // reason: the listener reports `InboundCircuitEstablished` when the
        // relay's `STOP` stream arrives, and the upgrade that produces the
        // local `ConnectionEstablished` happens after. `src_peer_id` is the far
        // end of the circuit.
        SwarmEvent::Behaviour(BehaviourEvent::RelayClient(
            libp2p::relay::client::Event::InboundCircuitEstablished { src_peer_id, limit },
        )) => {
            let limit = limit.map(|l| super::state::RelayLimit {
                duration: l.duration(),
                data_in_bytes: l.data_in_bytes(),
            });
            if let Some(id) = pair_relay_limit(
                state,
                src_peer_id,
                crate::conn_info::ConnDirection::Inbound,
                limit,
            ) {
                log_relayed_connection(state, id);
            }
        }
        // Local reachability change: the DHT mode and the relay finder move
        // together.
        //
        // The two live in one arm because they are the same transition: the
        // DHT switches to client mode and the relay finder starts exactly when
        // AutoNAT reports Private/Unknown, and to server mode with the finder
        // stopped when it reports Public.
        SwarmEvent::Behaviour(BehaviourEvent::Autonat(autonat::Event::StatusChanged {
            old,
            new,
        })) => {
            tracing::debug!(?old, ?new, "AutoNAT status changed");
            super::event_helpers::on_reachability_changed(swarm, state, new)
        }
        SwarmEvent::Behaviour(BehaviourEvent::Dcutr(dcutr::Event {
            remote_peer_id,
            result,
        })) => match result {
            Ok(connection) => {
                tracing::debug!(
                    peer = %crate::short_peer_id(&remote_peer_id),
                    connection_id = %connection,
                    "DCUtR direct upgrade succeeded"
                );
            }
            Err(error) => {
                let error = crate::redact_peer_addrs(&error.to_string());
                tracing::debug!(
                    peer = %crate::short_peer_id(&remote_peer_id),
                    error = %error,
                    "DCUtR direct upgrade failed"
                );
            }
        },
        SwarmEvent::ExternalAddrConfirmed { address } => {
            let address = crate::redact_peer_addrs(&address.to_string());
            tracing::debug!(address = %address, "external address confirmed");
        }
        SwarmEvent::ExternalAddrExpired { address } => {
            let address = crate::redact_peer_addrs(&address.to_string());
            tracing::debug!(address = %address, "external address expired");
        }
        SwarmEvent::Behaviour(BehaviourEvent::RelayServer(relay::Event::StatusChanged {
            status,
        })) => {
            tracing::debug!(?status, "relay server status changed");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn_info::ConnDirection;
    use std::time::Duration;

    fn limit(data_in_bytes: u64) -> Option<crate::node::RelayLimit> {
        Some(crate::node::RelayLimit {
            duration: Some(Duration::from_secs(60)),
            data_in_bytes: Some(data_in_bytes),
        })
    }

    #[test]
    fn pending_relay_limits_take_the_newest_and_drop_leftovers() {
        let mut state = State::for_test();
        let peer = PeerId::random();
        let direction = ConnDirection::Outbound;
        assert!(pair_relay_limit(&mut state, peer, direction, limit(10)).is_none());
        assert!(pair_relay_limit(&mut state, peer, direction, limit(20)).is_none());
        let taken = take_relay_limit(&mut state, peer, direction, true).expect("parked limit");
        assert_eq!(taken.unwrap().data_in_bytes, Some(20));
        assert!(state.pending_relay_limits.is_empty());
        assert!(take_relay_limit(&mut state, peer, direction, true).is_none());
    }

    #[test]
    fn direct_connections_do_not_take_pending_relay_limits() {
        let mut state = State::for_test();
        let peer = PeerId::random();
        let direction = ConnDirection::Inbound;
        assert!(pair_relay_limit(&mut state, peer, direction, limit(5)).is_none());
        assert!(take_relay_limit(&mut state, peer, direction, false).is_none());
        assert!(!state.pending_relay_limits.is_empty());
    }

    #[test]
    fn expired_pending_relay_limits_are_purged() {
        let mut state = State::for_test();
        let peer = PeerId::random();
        let direction = ConnDirection::Outbound;
        let old = tokio::time::Instant::now() - PENDING_RELAY_LIMIT_TTL - Duration::from_secs(1);
        state.pending_relay_limits.insert(
            (peer, direction),
            vec![crate::node::state::PendingRelayLimit {
                limit: limit(1),
                at: old,
            }],
        );
        purge_pending_relay_limits(&mut state);
        assert!(state.pending_relay_limits.is_empty());
    }
}
