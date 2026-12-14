//! The 50 ms deadline pass: turns caller deadlines into finished lookups.

use std::time::Duration;

use libp2p::{Swarm, kad::QueryId};

use crate::{
    behaviour::Behaviour,
    error::Error,
    node::{PendingQuery, State},
};

pub(crate) fn expire_pending(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    let now = tokio::time::Instant::now();

    // The routing table is frozen one minute after the second refresh
    // finishes: every entry's replaceable flag is cleared, and from then on a
    // full bucket rejects a newcomer instead of evicting. The deadline is armed
    // by `refresh::finish_cpl_pass`, the end of a pass.
    //
    // A pending timer is cancelled when an add lands on an empty table, because
    // that starts a new bootstrap episode. The actor owns the deadline, so it
    // compares the behaviour's epoch to notice the same transition.
    if state.rt_freeze_at.is_some() {
        let epoch = swarm.behaviour().kad.bootstrap_epoch();
        if epoch != state.rt_freeze_epoch {
            state.rt_freeze_at = None;
        } else if let Some(at) = state.rt_freeze_at
            && now >= at
        {
            state.rt_freeze_at = None;
            swarm.behaviour_mut().kad.mark_all_peers_irreplaceable();
        }
    }

    // Each per-CPL lookup gets a 10 s timeout and then the pass moves on: a
    // timeout is swallowed as success. The lookup itself is finished here so
    // the pool does not keep a query the pass has stopped waiting for — the
    // pass's deferred cancel does the same.
    if state.cpl_refresh_deadline.is_some_and(|at| now >= at) {
        if let Some(qid) = state.cpl_refresh_self.take() {
            // The self lookup timed out: the pass treats its own deadline as
            // success, but the CPL timestamp is not reset (only a completed
            // `GetClosestPeers` resets it).
            state.cpl_refresh_deadline = None;
            if let Some(mut q) = swarm.behaviour_mut().kad.query_mut(&qid) {
                q.finish();
            }
        } else {
            crate::dht::refresh::cpl_refresh_timed_out(swarm, state);
        }
    }

    let mut abandoned: Vec<QueryId> = Vec::new();
    let mut to_finish: Vec<QueryId> = Vec::new();

    for (id, q) in state.pending_queries.iter_mut() {
        let PendingQuery::ClosestPeers {
            deadline,
            forced_finish_at,
            deadline_hit,
            stop_peer,
            pinned,
            ..
        } = q;
        // The stop condition is evaluated on every loop iteration: `find_peer`
        // stops as soon as the target is connected. Check it on each tick
        // rather than waiting for β termination.
        if let (Some(target), false) = (stop_peer, *pinned)
            && swarm.is_connected(target)
        {
            *pinned = true;
            to_finish.push(*id);
            continue;
        }
        match forced_finish_at {
            None if *deadline <= now => {
                // On deadline expiry the query is terminated and the lookup
                // result construction returns whatever peer set it has;
                // `find_peer` still scans that partial set. Ask the behaviour to
                // finish so its final event carries the partial peer set.
                *forced_finish_at = Some(now + Duration::from_secs(5));
                // `GetClosestPeers` reports the deadline and skips the CPL
                // reset for a lookup that did not complete; the final event
                // alone cannot tell the two apart.
                *deadline_hit = true;
                to_finish.push(*id);
            }
            Some(at) if *at <= now => abandoned.push(*id),
            _ => {}
        }
    }

    for id in to_finish {
        if let Some(mut q) = swarm.behaviour_mut().kad.query_mut(&id) {
            q.finish();
        }
    }
    for id in abandoned {
        if let Some(PendingQuery::ClosestPeers { reply, .. }) = state.pending_queries.remove(&id) {
            let _ = reply.send(Err(Error::Timeout));
        }
    }
}
