//! The `Command` arm of the actor loop: every call the public API makes.

use libp2p::{Swarm, swarm::dial_opts::DialOpts};

use crate::{
    behaviour::Behaviour,
    command::Command,
    dht::{
        bootstrap::{self, routing_table_peer_ids},
        refresh,
    },
    error::{Error, RelaySeedError},
    node::{ConnRecord, PendingDial, PendingQuery, State},
};

/// Order two connection lists the way a real consumer does.
///
/// Peer connections are returned unordered, so there is no ordering to
/// inherit. A downstream that displays the list nevertheless needs a stable
/// order, and `opened` alone is not one: two connections established in the
/// same millisecond would keep whatever order the `HashMap` produced. The
/// tiebreakers are `remote_addr` then `local_addr`, which distinguishes any
/// two live connections a peer can hold.
fn sort_conns(conns: &mut [crate::ConnInfo]) {
    conns.sort_by(|a, b| {
        a.opened
            .cmp(&b.opened)
            .then_with(|| a.remote_addr.to_string().cmp(&b.remote_addr.to_string()))
            .then_with(|| {
                a.local_addr
                    .as_ref()
                    .map(|m| m.to_string())
                    .cmp(&b.local_addr.as_ref().map(|m| m.to_string()))
            })
    });
}

/// Build the public [`crate::ConnInfo`] for one connection.
///
/// The stream count belongs to the connection, not the peer, which is why the
/// counts are keyed by connection id rather than by peer.
fn conn_info(
    record: &ConnRecord,
    streams: &std::collections::HashMap<libp2p::swarm::ConnectionId, usize>,
    connection_id: libp2p::swarm::ConnectionId,
) -> crate::ConnInfo {
    crate::ConnInfo {
        peer_id: record.peer,
        direction: record.direction,
        relayed: record.relayed,
        limited: record.limited,
        limit_duration: record.limit.as_ref().and_then(|l| l.duration),
        limit_data: record.limit.as_ref().and_then(|l| l.data_in_bytes),
        remote_addr: record.remote.clone(),
        local_addr: record.local.clone(),
        transport: record.transport(),
        opened: record.opened,
        num_streams: streams.get(&connection_id).copied().unwrap_or(0),
    }
}

/// The local address set the node can advertise, over the inputs this crate
/// has: the swarm's listeners resolved through the interfaces plus the NAT
/// mappings.
///
/// Observed addresses are the one appender this crate does not have; identify
/// observations are dropped before address translation on purpose, so there is
/// no address for it to contribute.
pub(crate) fn current_local_addrs(
    swarm: &Swarm<Behaviour>,
    state: &State,
) -> Vec<libp2p::Multiaddr> {
    let listen: Vec<libp2p::Multiaddr> = swarm.listeners().cloned().collect();
    if listen.is_empty() {
        return Vec::new();
    }
    let iface = crate::autonat_v2::addrs_manager::cached_interface_multiaddrs();
    let nat_addrs: Vec<libp2p::Multiaddr> = state
        .nat
        .as_ref()
        .map(|nat| {
            // The NAT task publishes one mapping per listen address; look
            // each listen address up in that table.
            let table = nat.shared.lock().unwrap_or_else(|e| e.into_inner());
            listen
                .iter()
                .filter_map(|l| {
                    table
                        .iter()
                        .find(|(from, _)| from == l)
                        .map(|(_, ext)| ext.clone())
                })
                .collect()
        })
        .unwrap_or_default();
    crate::autonat_v2::addrs_manager::local_addrs(&listen, &nat_addrs, &iface)
}

/// The advertised address set: the dialable set computed from the cached local
/// addresses plus the address factory.
///
/// The raw listener set is deliberately **not** returned: an address the
/// tracker confirmed unreachable is removed, and while nothing is confirmed
/// reachable the relay addresses are added so a NAT-ed node still advertises a
/// way in.
///
/// This is also the input and output point of the operator's `AddrsFactory`:
/// the same set is returned to callers and fed to identify's advertisement by
/// [`refresh_advertised_addrs`].
pub(crate) fn host_addrs(swarm: &Swarm<Behaviour>, state: &State) -> Vec<libp2p::Multiaddr> {
    let local = current_local_addrs(swarm, state);
    let relay: Vec<libp2p::Multiaddr> = state
        .autorelay
        .as_ref()
        .map(|ar| ar.published().to_vec())
        .unwrap_or_default();
    let (reachable, unreachable) = match state.confirmed.as_ref() {
        Some(shared) => {
            let sets = shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let (r, u, _) = crate::autonat_v2::addrs_manager::confirmed_addrs(sets, &local);
            (r, u)
        }
        None => (Vec::new(), Vec::new()),
    };
    let mut addrs = crate::autonat_v2::addrs_manager::get_dialable_addrs(
        &local,
        &reachable,
        &unreachable,
        &relay,
        state.confirmed.is_some(),
        state.host_reachability == crate::autonat_v2::Reachability::Private,
    );
    // `external_address` stands in for a declared factory output: a non-empty
    // list replaces the dialable set rather than being appended to it.
    if !state.external_addrs.is_empty() {
        addrs = state.external_addrs.clone();
    }
    // Apply the operator's factory last.
    if let Some(factory) = state.addrs_factory.as_ref() {
        addrs = factory(addrs);
    }
    addrs.sort();
    addrs.dedup();
    addrs
}

/// Feeds the factory output to identify, so what peers learn matches
/// [`host_addrs`]; the address manager is the single source for both.
///
/// The actor sees a `SwarmEvent` only after the behaviour processed it, so
/// identify cannot recompute this itself; [`crate::node::sync_tracker_addrs`]
/// callers run this right after the listen set changes, and the actor's
/// five-second address ticker catches everything else.
pub(crate) fn refresh_advertised_addrs(swarm: &mut Swarm<Behaviour>, state: &State) {
    if state.addrs_factory.is_none() {
        return;
    }
    let set: std::collections::HashSet<libp2p::Multiaddr> =
        host_addrs(swarm, state).into_iter().collect();
    swarm.behaviour_mut().identify.set_addr_override(Some(set));
}

/// Returns false when the actor should stop.
pub(crate) fn handle_command(
    swarm: &mut Swarm<Behaviour>,
    cmd: Command,
    state: &mut State,
) -> bool {
    match cmd {
        Command::Shutdown => {
            return false;
        }
        Command::ListenAddrs { reply } => {
            // `swarm.listeners()` covers every transport listener, including
            // the relay client's once a reservation is accepted. AutoRelay also
            // keeps the addresses it published; that set is what survives the
            // moment between a renewal dropping one listener and the next one
            // reporting its address.
            let mut addrs: Vec<libp2p::Multiaddr> = swarm.listeners().cloned().collect();
            if let Some(ar) = state.autorelay.as_ref() {
                for a in ar.published() {
                    if !addrs.contains(a) {
                        addrs.push(a.clone());
                    }
                }
            }
            let _ = reply.send(addrs);
        }
        Command::HostAddrs { reply } => {
            let _ = reply.send(host_addrs(swarm, state));
        }
        Command::ConfirmedAddrs { reply } => {
            // The confirmed sets are the tracker's sets reduced to the
            // addresses still listened on. Without AutoNATv2 there is no
            // tracker and the sets are empty.
            let (reachable, unreachable, unknown) = match state.confirmed.as_ref() {
                Some(shared) => {
                    let sets = shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let local = current_local_addrs(swarm, state);
                    crate::autonat_v2::addrs_manager::confirmed_addrs(sets, &local)
                }
                None => (Vec::new(), Vec::new(), Vec::new()),
            };
            let _ = reply.send((reachable, unreachable, unknown));
        }
        Command::SyncAddrs => {
            crate::node::sync_tracker_addrs(swarm, state);
            crate::node::refresh_advertised_addrs(swarm, state);
        }
        Command::Listen { addr, reply } => {
            let res = swarm
                .listen_on(addr)
                .map(|_| ())
                .map_err(|e| Error::Transport(crate::redact_peer_addrs(&e.to_string())));
            let _ = reply.send(res);
        }
        Command::ConnectedPeers { reply } => {
            let _ = reply.send(swarm.connected_peers().cloned().collect());
        }
        Command::Conns { reply } => {
            let streams = state
                .stream_counts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let mut conns: Vec<crate::ConnInfo> = state
                .conns
                .iter()
                .map(|(id, record)| conn_info(record, &streams, *id))
                .collect();
            sort_conns(&mut conns);
            let _ = reply.send(conns);
        }
        Command::ConnsToPeer { peer, reply } => {
            let streams = state
                .stream_counts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let mut conns: Vec<crate::ConnInfo> = state
                .conns
                .iter()
                .filter(|(_, record)| record.peer == peer)
                .map(|(id, record)| conn_info(record, &streams, *id))
                .collect();
            sort_conns(&mut conns);
            let _ = reply.send(conns);
        }
        Command::ConnInfo {
            connection_id,
            reply,
        } => {
            // Answer from the live record. A closed connection has already
            // been removed, so the caller gets `None`.
            let info = state.conns.get(&connection_id).map(|record| {
                let streams = state
                    .stream_counts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                conn_info(record, &streams, connection_id)
            });
            let _ = reply.send(info);
        }
        Command::PeerAddrs { peer, reply } => {
            let mut addrs = state.live_peer_addrs(&peer);
            // The routing table is the authoritative source for peers that made
            // it in; the peerstore covers everyone else we merely heard about.
            for bucket in swarm.behaviour_mut().kad.kbuckets() {
                for entry in bucket.iter() {
                    if *entry.node.key.preimage() == peer {
                        for a in entry.node.value.iter() {
                            if !addrs.contains(a) {
                                addrs.push(a.clone());
                            }
                        }
                    }
                }
            }
            let _ = reply.send(addrs);
        }
        Command::ClearPeerAddrs { peer, reply } => {
            // Clearing a peer's addresses deletes the address slice and
            // nothing else: the peer id, its keys, protocols and metadata stay.
            // The node's peerstore is the actor's map plus the behaviour's
            // address cache, so both halves are cleared.
            state.peerstore.remove(&peer);
            swarm.behaviour_mut().kad.clear_cached_addresses(&peer);
            if let Some(ar) = state.autorelay.as_mut() {
                ar.remove_seed(peer);
            }
            let _ = reply.send(());
        }
        Command::RoutingTablePeers { reply } => {
            let _ = reply.send(routing_table_peer_ids(swarm));
        }
        Command::RoutingTableBucketCount { reply } => {
            let _ = reply.send(swarm.behaviour().kad.bucket_count());
        }
        Command::ClearBackoff { peer, reply } => {
            // Clear the peer's whole backoff entry, on every address, and
            // touch nothing else — in particular not the routing table.
            state.dial_backoff.clear(peer);
            let _ = reply.send(());
        }
        Command::TagPeer {
            peer,
            tag,
            weight,
            reply,
        } => {
            state.tagged.entry(peer).or_default().insert(tag, weight);
            let _ = reply.send(());
        }
        Command::UntagPeer { peer, tag, reply } => {
            if let Some(tags) = state.tagged.get_mut(&peer) {
                tags.remove(&tag);
                if tags.is_empty() {
                    state.tagged.remove(&peer);
                }
            }
            let _ = reply.send(());
        }
        Command::ProtectPeer { peer, tag, reply } => {
            state.protected.entry(peer).or_default().insert(tag);
            let _ = reply.send(());
        }
        Command::UnprotectPeer { peer, tag, reply } => {
            if let Some(tags) = state.protected.get_mut(&peer) {
                tags.remove(&tag);
                if tags.is_empty() {
                    state.protected.remove(&peer);
                }
            }
            let _ = reply.send(());
        }
        Command::IsConnected { peer, reply } => {
            // `Connectedness(p) == Connected`, not a bare "is connected"
            // check: a peer reachable only over a circuit is `Limited`, so the
            // answer here is **false**. Asking the swarm would answer `true`
            // and make a relayed-only peer look direct to every caller of this
            // method.
            let _ = reply.send(
                crate::node::connectedness(&state.conns, peer)
                    == crate::node::Connectedness::Connected,
            );
        }
        Command::DisconnectPeer { peer, reply } => {
            // Deliberately does not touch the actor's connection tables: the
            // close goes through the network and the connmgr notifee cleans up
            // on the resulting `Disconnected` notification. Doing it here as
            // well would make a *failed* close erase the entry while the
            // connection is still live.
            let _ = swarm.disconnect_peer_id(peer);
            let _ = reply.send(());
        }
        Command::IsRelayConnection { peer, reply } => {
            // True only for `Connectedness::Limited`. Not merely "every
            // connection is relayed": `NotConnected` is not relay-only either,
            // and collapsing the two is exactly what the three-state enum
            // exists to prevent.
            let _ = reply.send(
                crate::node::connectedness(&state.conns, peer)
                    == crate::node::Connectedness::Limited,
            );
        }
        Command::SetStreamHandler { protocol, reply } => {
            let res = libp2p::swarm::StreamProtocol::try_from_owned(protocol)
                .map_err(|e| Error::InvalidProtocol(e.to_string()))
                .map(|p| swarm.behaviour_mut().stream.accept(p));
            let _ = reply.send(res);
        }
        Command::NewStream {
            peer,
            protocol,
            direct_only,
            timeout,
            reply,
        } => {
            // Stream opening is async: the substream is negotiated in the
            // background and the open resolves when negotiation finishes. Park
            // the reply in the behaviour and let the caller await it; blocking
            // here would stop the swarm from polling the handler that produces
            // the answer.
            let parsed = libp2p::swarm::StreamProtocol::try_from_owned(protocol)
                .map_err(|e| Error::InvalidProtocol(e.to_string()));
            match parsed {
                Ok(p) => {
                    swarm
                        .behaviour_mut()
                        .stream
                        .request_open(peer, p, direct_only, timeout, reply)
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
        }
        Command::AddAddress { info, reply } => {
            // The addresses land in the peerstore and **not** in the routing
            // table.
            //
            // Only the peerstore is written; the table is fed exclusively by
            // `peer_found`, which requires a passing lookup check. Seeding the
            // table here bypasses that check for exactly the peers the caller
            // knows least about.
            let peer_id = info.peer_id;
            let addrs = info.addrs;
            for a in addrs {
                crate::node::record_peer_addr(swarm, state, peer_id, &a);
            }
            if peer_id != *swarm.local_peer_id() {
                state.seeds.insert(peer_id);
                if let Some(ar) = state.autorelay.as_mut()
                    && !ar.is_seed(peer_id)
                {
                    ar.exclude_peer(peer_id, None);
                }
            }
            let _ = reply.send(Ok(()));
        }
        Command::AddAddressWithTtl { info, ttl, reply } => {
            let peer_id = info.peer_id;
            for a in info.addrs {
                crate::node::record_peer_addr_with_ttl(swarm, state, peer_id, &a, Some(ttl));
            }
            if peer_id != *swarm.local_peer_id() {
                state.seeds.insert(peer_id);
                if let Some(ar) = state.autorelay.as_mut()
                    && !ar.is_seed(peer_id)
                {
                    ar.exclude_peer(peer_id, Some(ttl));
                }
            }
            let _ = reply.send(Ok(()));
        }
        Command::AddRelaySeed { info, ttl, reply } => {
            let peer_id = info.peer_id;
            let direct = crate::autorelay::usable_seed_addrs(&info.addrs);
            let error = if peer_id == *swarm.local_peer_id() {
                Some(RelaySeedError::LocalPeer)
            } else if state.autorelay.is_none() {
                Some(RelaySeedError::NotEnabled)
            } else if !state
                .autorelay
                .as_ref()
                .is_some_and(|ar| ar.can_add_seed(peer_id))
            {
                Some(RelaySeedError::TableFull)
            } else if direct.is_empty() {
                Some(RelaySeedError::NoUsableAddresses)
            } else {
                None
            };
            if let Some(error) = error {
                let _ = reply.send(Err(error.into()));
                return true;
            }
            for a in info.addrs {
                match ttl {
                    Some(ttl) => {
                        crate::node::record_peer_addr_with_ttl(swarm, state, peer_id, &a, Some(ttl))
                    }
                    None => crate::node::record_peer_addr(swarm, state, peer_id, &a),
                }
            }
            let accepted = match state.autorelay.as_mut() {
                Some(ar) => match ttl {
                    Some(ttl) => ar.add_seed_with_ttl(peer_id, direct, ttl),
                    None => ar.add_seed(peer_id, direct),
                },
                None => false,
            };
            if accepted {
                let _ = reply.send(Ok(()));
            } else {
                let _ = reply.send(Err(RelaySeedError::NoUsableAddresses.into()));
            }
            return true;
        }
        Command::Dial {
            peer,
            mut addrs,
            reply,
        } => {
            // `connect` resolves only once the connection is up, so the reply
            // is parked here and fired from `ConnectionEstablished`.
            if swarm.is_connected(&peer) {
                let _ = reply.send(Ok(()));
                return true;
            }
            // A dial already in flight for this peer is **joined**, not
            // rejected. The kad behaviour starts its own dial for every peer it
            // wants to query, so without this the follow-up phase fails
            // instantly for every peer the lookup is concurrently dialling,
            // which is most of them.
            if let Some((_, dial)) = state.pending_dials.iter_mut().find(|(_, d)| d.peer == peer) {
                dial.waiters.push(reply);
                return true;
            }
            // An address on backoff is refused, and with every address refused
            // the dial fails without touching the network. Filter first so the
            // same holds here.
            let skipped: Vec<_> = addrs
                .iter()
                .filter(|a| state.dial_backoff.backoff(peer, a))
                .cloned()
                .collect();
            if !skipped.is_empty() {
                addrs.retain(|a| !state.dial_backoff.backoff(peer, a));
                tracing::debug!(
                    peer = %crate::short_peer_id(&peer),
                    skipped = skipped.len(),
                    remaining = addrs.len(),
                    "dialing past addresses on backoff"
                );
            }
            if addrs.is_empty() {
                // A dial whose every address is backing off fails without a
                // packet, with the backoff error.
                let _ = reply.send(Err(Error::DialBackoff));
                return true;
            }
            let opts = DialOpts::peer_id(peer).addresses(addrs.clone()).build();
            let conn_id = opts.connection_id();
            match swarm.dial(opts) {
                Ok(()) => {
                    state.dial_addrs.insert(conn_id, addrs);
                    state.pending_dials.insert(
                        conn_id,
                        PendingDial {
                            peer,
                            reply,
                            waiters: Vec::new(),
                        },
                    );
                }
                // A dial attempt already in flight is waited on instead of
                // failing. The attempt may belong to the kad behaviour, whose
                // `ToSwarm::Dial` never appears in `pending_dials`, so this
                // waiter is parked by peer.
                Err(libp2p::swarm::DialError::DialPeerConditionFalse(_)) => {
                    state.peer_dial_waiters.entry(peer).or_default().push(reply);
                }
                Err(e) => {
                    let _ = reply.send(Err(Error::Transport(crate::redact_peer_addrs(
                        &e.to_string(),
                    ))));
                }
            }
        }
        Command::AbandonDial { peer } => {
            // Drop only this peer's parked replies. With a dial-id key there is
            // exactly one live attempt per caller, and a concurrent dial started
            // by kad must not have its reply dropped too.
            state.pending_dials.retain(|_, d| d.peer != peer);
        }
        Command::GetClosestPeers {
            key,
            timeout,
            stop_peer,
            reset_cpl,
            reply,
        } => {
            // With no seed in the routing table the lookup must fail with
            // `Error::LookupFailure` before a query is even created. Running
            // the lookup anyway makes the empty iterator "finish" instantly and
            // reports success with an empty peer set, which is never correct.
            if bootstrap::routing_table_size(swarm) == 0 {
                let _ = reply.send(Err(Error::LookupFailure));
                return true;
            }
            let qid = swarm.behaviour_mut().kad.get_closest_peers_k(key.clone());
            state.pending_queries.insert(
                qid,
                PendingQuery::ClosestPeers {
                    reply,
                    key,
                    deadline: tokio::time::Instant::now() + timeout,
                    forced_finish_at: None,
                    deadline_hit: false,
                    stop_peer,
                    pinned: false,
                    reset_cpl,
                },
            );
        }
        Command::RefreshRoutingTable { reply } => {
            // A non-forced refresh request. This one **waits** on the
            // manager's channel instead of dropping the request when a pass is
            // running — that is the difference from `request_refresh`, which
            // never waits and is what the node uses for its own periodic
            // triggers.
            //
            // The reply is parked until the pass finishes, so a caller that
            // awaits it is guaranteed a full pass after this moment.
            state.refresh_requested = true;
            state.refresh_waiters.push(reply);
        }
        Command::ForceRefresh { reply } => {
            // A forced refresh request: the same waiter, but the pass takes
            // the forced branch, refreshing every CPL regardless of
            // `cpl_refreshed_at`.
            state.refresh_requested = true;
            state.refresh_requested_forced = true;
            state.refresh_waiters.push(reply);
        }
        Command::Bootstrap { reply } => {
            // Bootstrap signals the fix-low-peers loop and requests a refresh.
            //
            // The signal is **not** a direct `fix_low_peers` call: the loop
            // runs that pass when it gets the signal. `fix_low_peers` is what
            // probes connected peers and seeds the routing table when it is
            // still empty. Doing the seeding here would seed before the
            // connected-peer probe has had its chance, and would do it on every
            // `Bootstrap()` even when the table is not empty.
            state.fix_low_peers_pending = true;
            // A non-forced, non-blocking refresh request whose first act is
            // the self lookup.
            refresh::request_refresh(state, false);
            let _ = reply.send(Ok(()));
        }
        Command::RefreshSelf { reply } => {
            // Run a closest-peers lookup on our own ID, which dials the k
            // nearest nodes. Each of them files our addresses in its peerstore
            // and, via its own connection/identify handling, its routing table,
            // which is what makes us findable.
            //
            // This is `Node::refresh_self`, the only caller-facing operation
            // that asks for exactly the self lookup and nothing else, so it
            // issues the lookup itself rather than queueing a whole pass.
            //
            // No seed dial here: the self lookup does not fix the low-peer
            // state, and on an empty table there is no nearest peer, so the
            // lookup fails with `Error::LookupFailure` — an error the refresh
            // pass records and moves on from. Filling the table is
            // `Bootstrap()`'s job.
            //
            // Report that error instead of starting the lookup: an empty seed
            // set makes the query "finish" at once and report success, which
            // is not the caller-visible contract.
            if bootstrap::routing_table_size(swarm) == 0 {
                let _ = reply.send(Err(Error::LookupFailure));
                return true;
            }
            let key = swarm.local_peer_id().to_bytes();
            let qid = swarm.behaviour_mut().kad.get_closest_peers_k(key);
            state.pending_self_refresh.insert(qid, reply);
        }
    }
    true
}
