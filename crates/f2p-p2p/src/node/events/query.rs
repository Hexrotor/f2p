//! The outbound-query result path: the `OutboundQueryProgressed` arm of
//! [`super::handle_event`]. Split out because it is one arm of nearly two
//! hundred lines, not a second event source.

use libp2p::{
    Swarm,
    kad::{self, GetClosestPeersError, QueryId, QueryResult},
};

use crate::{
    behaviour::Behaviour,
    dht::{
        refresh::{self, reset_cpl_refreshed},
        valid_peer_found,
    },
    node::{PendingQuery, State},
    peer_info::PeerInfo,
};

pub(super) fn on_outbound_query_progressed(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    id: QueryId,
    result: QueryResult,
    step: libp2p::kad::ProgressStep,
) {
    // The stop condition is evaluated after every peer's update lands — not on
    // a clock. The 50 ms tick in `timers.rs` catches a target that connected
    // between events; this catches the one whose connection is what made the
    // response arrive (the target answering a FIND_NODE over the very stream
    // the lookup opened). Without it the lookup keeps issuing α more requests
    // — a full extra round trip — after it should already have returned.
    if !step.last
        && let Some(PendingQuery::ClosestPeers {
            stop_peer: Some(target),
            pinned,
            ..
        }) = state.pending_queries.get_mut(&id)
        && !*pinned
        && swarm.is_connected(target)
    {
        *pinned = true;
        if let Some(mut q) = swarm.behaviour_mut().kad.query_mut(&id) {
            q.finish();
        }
    }

    // Addresses of every peer a lookup hears about go straight into the
    // peerstore, which is what makes `find_peer` able to return addresses for a
    // peer it never queried. This must cover the timeout payload too: kad
    // reports the peers it heard in `GetClosestPeersError::Timeout { peers }`,
    // and dropping them would leave `find_peer` with an empty address list for
    // a target that only the timed-out lookup had heard of.
    let timed_out_peers = match &result {
        QueryResult::GetClosestPeers(Ok(ok)) => Some(&ok.peers),
        QueryResult::GetClosestPeers(Err(GetClosestPeersError::Timeout { peers, .. })) => {
            Some(peers)
        }
        _ => None,
    };
    // Every peer that just answered has its clock bumped, which is what stops
    // a refresh's own queries from being re-probed by the very next liveness
    // sweep.
    if let QueryResult::GetClosestPeers(Ok(ok)) = &result {
        let now = tokio::time::Instant::now();
        for p in &ok.queried {
            state.last_query_at.insert(*p, now);
        }
    }
    if let Some(peers) = timed_out_peers {
        // Addresses for self or for a peer we are already connected to are
        // dropped — "We have better ones". The connection and identify paths
        // record those; a lookup response's copy may be stale or relayed.
        let local = *swarm.local_peer_id();
        for p in peers {
            if p.peer_id == local || swarm.is_connected(&p.peer_id) {
                continue;
            }
            for a in &p.addrs {
                super::super::event_helpers::record_peer_addr(swarm, state, p.peer_id, a);
            }
        }
    }
    if !step.last {
        return;
    }
    // The self lookup is the first act of every refresh pass, awaited before
    // the CPL loop.
    if state.cpl_refresh_self == Some(id) {
        let self_key = swarm.local_peer_id().to_bytes();
        refresh::query_for_self_finished(
            state,
            &self_key,
            matches!(result, QueryResult::GetClosestPeers(Ok(_))),
        );
        return;
    }
    // The CPL lookup the per-CPL pass started has finished, so advance the
    // pass. `Ok` means the lookup completed and resets the CPL's timestamp; a
    // timeout is reported as `Err` here but is still swallowed and the pass
    // moves on, which is what `false` reproduces.
    if state.cpl_refresh_in_flight.map(|(qid, _)| qid) == Some(id) {
        refresh::cpl_refresh_finished(
            swarm,
            state,
            matches!(result, QueryResult::GetClosestPeers(Ok(_))),
        );
        return;
    }
    // The liveness sweep's answer: an answering peer is alive and its clock is
    // reset; a silent one is removed from the routing table.
    //
    // The probe's **failure** rule is stronger than "the request errored": a
    // peer that answers a FIND_NODE for its own ID with an empty closer list,
    // on a table that already holds a bucket's worth of peers, is rejected
    // exactly like one that did not answer at all. The same check runs for
    // `peer_found` admission and the liveness sweep, so both apply the same
    // rule.
    if let Some(peer) = state.liveness_checks.remove(&id) {
        if super::super::event_helpers::lookup_check_verdict(swarm, &result) {
            state
                .last_query_at
                .insert(peer, tokio::time::Instant::now());
        } else {
            tracing::debug!(peer = %crate::short_peer_id(&peer), "evicting peer after failed liveness check");
            // `RemovePeer` fires the peer-removed hook only when the peer was
            // in the table; that hook is what the node turns into
            // `peer_removed_from_connmgr`, so nothing else to do here.
            swarm.behaviour_mut().kad.remove_peer(&peer);
        }
        return;
    }
    // The `peer_found` probe's answer decides whether the peer may enter the
    // routing table.
    //
    // A peer is admitted whenever its request succeeded, except when it
    // answered with an empty list *and* the table already holds a full
    // bucket's worth of peers. The empty answer is legal on a small table, and
    // the `Answered`/`Failed` split already carries the request error, since a
    // fixed-peer query also "finishes" on request failure.
    if let Some(peer) = state.lookup_checks.in_flight.remove(&id) {
        if super::super::event_helpers::lookup_check_verdict(swarm, &result) {
            valid_peer_found(swarm, state, peer);
            // Every newly added peer requests a fix-low-peers pass, and that
            // request is **non-blocking**: a one-slot signal, so however many
            // peers arrive at once, they collapse into at most one pending
            // `fix_low_peers` call.
            //
            // Running `fix_low_peers` synchronously here instead makes the
            // loop feedback on itself: every admitted peer probes every
            // connected peer, every probe that answers is admitted, and each
            // admission starts another self lookup. That is what drove the
            // connection count to 93, far above the intended target.
            state.fix_low_peers_pending = true;
        } else {
            tracing::debug!(peer = %crate::short_peer_id(&peer), "lookup check failed");
        }
        return;
    }
    // A **completed** lookup resets the refresh timer of the CPL it touched;
    // an un-completed one resets nothing. A kad `Timeout` result is an
    // un-completed lookup, so it resets nothing — resetting there would
    // suppress a refresh that should still run.
    //
    // A lookup the actor force-finished at the caller's deadline arrives as
    // `Ok` (kad has no other way to end a query early), but it is equally
    // un-completed: `deadline_hit` carries that distinction.
    //
    // `find_peer` never resets; its command sets `reset_cpl = false`. The
    // self-lookup counts too: it is the first act of a refresh pass.
    let deadline_hit = matches!(
        state.pending_queries.get(&id),
        Some(PendingQuery::ClosestPeers {
            deadline_hit: true,
            ..
        })
    );
    let completed = !deadline_hit && matches!(result, QueryResult::GetClosestPeers(Ok(_)));
    if completed
        && let Some(key) = match state.pending_queries.get(&id) {
            Some(PendingQuery::ClosestPeers {
                key,
                reset_cpl: true,
                ..
            }) => Some(key.clone()),
            Some(PendingQuery::ClosestPeers { .. }) => None,
            None => state
                .pending_self_refresh
                .contains_key(&id)
                .then(|| swarm.local_peer_id().to_bytes()),
        }
    {
        reset_cpl_refreshed(state, &key);
    }
    if let Some(reply) = state.pending_self_refresh.remove(&id) {
        // The pass's completion event fires at the end of the whole pass, i.e.
        // after every CPL, not after the self lookup. The pass's own
        // completion is what advances `bootstrapCount` and arms the freeze
        // timer; see `refresh::finish_cpl_pass`.
        let _ = reply.send(Ok(()));
        return;
    }
    if let Some(PendingQuery::ClosestPeers {
        reply,
        deadline_hit,
        ..
    }) = state.pending_queries.remove(&id)
        && let QueryResult::GetClosestPeers(res) = result
    {
        let (peers, queried, waiting) = match res {
            Ok(ok) => (ok.peers, ok.queried, ok.waiting),
            Err(GetClosestPeersError::Timeout {
                peers,
                queried,
                waiting,
                ..
            }) => (peers, queried, waiting),
        };
        let _ = reply.send(Ok(crate::command::LookupOutcome {
            peers: to_peer_infos(peers),
            queried,
            waiting,
            deadline_hit,
        }));
    }
}

fn to_peer_infos(peers: Vec<kad::PeerInfo>) -> Vec<PeerInfo> {
    peers
        .into_iter()
        .map(|p| PeerInfo::new(p.peer_id, p.addrs))
        .collect()
}
