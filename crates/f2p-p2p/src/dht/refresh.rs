//! Routing-table liveness checks and per-CPL refresh.

use std::time::Duration;

use libp2p::Swarm;

use crate::{
    behaviour::Behaviour,
    dht::bootstrap::{routing_table_peer_ids, routing_table_size},
    node::State,
};

/// The budget each liveness-check worker gets for connecting plus the ping.
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(10);

/// One per-CPL refresh lookup gets ten seconds before the manager gives up on
/// it and moves to the next CPL.
pub(crate) const REFRESH_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// The delay between the second finished refresh and marking all peers
/// irreplaceable.
pub(crate) const RT_FREEZE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a routing-table peer may go without answering us before
/// `ping_and_evict_peers` checks whether it is still alive.
///
/// The formula estimates the time after which a refresh cycle would have
/// queried the peer at least once, given that each refresh loads alpha of a
/// bucket's K slots at random:
///
///   log(1/K) / log(1 - alpha/K) * RefreshInterval      when alpha < K
///   RefreshInterval                                     otherwise
///
/// The refresh sweep uses this value to decide which routing-table peers get
/// a liveness probe before the per-CPL walk starts.
pub(crate) fn liveness_threshold(
    concurrency: usize,
    bucket_size: usize,
    refresh: Duration,
) -> Duration {
    if concurrency < bucket_size && concurrency > 0 {
        let k = bucket_size as f64;
        let a = concurrency as f64;
        let ratio = (1.0 / k).ln() / (1.0 - a / k).ln();
        refresh.mul_f64(ratio)
    } else {
        refresh
    }
}

/// [`liveness_threshold`] for a [`crate::DhtConfig`]. A zero in either field
/// means "use the default", so the same defaults the kademlia behaviour is
/// configured with are substituted here — otherwise a `DhtConfig` left at zero
/// would compute the threshold with α=0/K=0 while the query engine ran with
/// α=10/K=20.
pub(crate) fn liveness_threshold_for(cfg: &crate::DhtConfig) -> Duration {
    let concurrency = if cfg.concurrency == 0 {
        crate::builder::DEFAULT_CONCURRENCY.get()
    } else {
        cfg.concurrency
    };
    let bucket_size = if cfg.bucket_size == 0 {
        crate::builder::DEFAULT_BUCKET_SIZE.get()
    } else {
        cfg.bucket_size
    };
    liveness_threshold(concurrency, bucket_size, cfg.refresh_interval)
}

/// Extension: the pass's upper CPL bound.
///
/// `limit == 0` is `min(max, MAX_CPL_FOR_REFRESH)`; a positive limit stops the
/// walk earlier. The self-query runs before the walk either way, so
/// reachability for lookups of this node is unchanged.
pub(crate) fn refresh_cpl_max(max: usize, limit: usize) -> usize {
    let cap = max.min(libp2p::kad::MAX_CPL_FOR_REFRESH);
    if limit == 0 { cap } else { cap.min(limit) }
}

/// Asks for a non-forced pass, dropping the request when one is already
/// running.
///
/// A request made while the manager is busy with liveness checks or a refresh
/// pass is discarded rather than queued. A request that lands while a pass is
/// merely *pending* here upgrades it to forced when asked to, which is how
/// simultaneous triggers are batched.
///
/// The first check is the refresh hold: while a routing-table restore is
/// dialling saved peers, the request is remembered as deferred and started
/// when the hold ends. The hold only exists when the snapshot had peers to
/// restore, i.e. after the first save — a first run never holds.
pub(crate) fn request_refresh(state: &mut State, forced: bool) {
    if state.seeding.refresh_held {
        state.seeding.refresh_deferred = true;
        return;
    }
    // A non-forced request is discarded while a pass runs (`cpl_pass_started`,
    // which covers the liveness checks, the self-query and the whole CPL
    // walk) instead of being queued. Queuing it instead would run a full extra
    // pass.
    //
    // `refresh_requested` is the **blocking** refresh queue
    // (`request_refresh_waiting`), which is deliberately not dropped; a plain
    // non-forced request must not use it.
    if state.cpl_pass_started {
        return;
    }
    state.cpl_refresh_pending = true;
    state.cpl_refresh_forced |= forced;
}

/// The **blocking** refresh request, used when releasing a refresh hold.
///
/// Unlike the non-forced request, this one is queued rather than dropped while
/// a pass runs. The actor has no waiter here — `refresh_requested` is the same
/// queue the command path uses, and the tick starts the pass once the running
/// one ends.
pub(crate) fn request_refresh_waiting(state: &mut State, forced: bool) {
    state.refresh_requested = true;
    state.refresh_requested_forced |= forced;
}

/// Handles one tick of the refresh timer.
///
/// The ticker has capacity one: a tick that arrives while a refresh pass is
/// still running is queued and produces exactly one more cycle once it
/// returns; further ticks are dropped. [`State::refresh_tick_queued`] is that
/// one-slot buffer.
pub(crate) fn on_refresh_tick(state: &mut State) {
    if state.cpl_pass_started
        || state.cpl_refresh_pending
        || state.cpl_refresh_in_flight.is_some()
        || state.cpl_refresh_self.is_some()
    {
        state.refresh_tick_queued = true;
    } else {
        request_refresh(state, false);
    }
}

/// Pings every routing-table peer that has gone quiet for longer than
/// `threshold` and evicts the ones that do not answer.
///
/// This runs at the head of every refresh cycle, before the per-CPL pass.
/// Peers whose last successful outbound query is inside the grace window are
/// skipped entirely, which is what keeps the steady-state cost near zero: a
/// table that a refresh just queried is not pinged.
///
/// The concurrency bound limits how many checks run at once; a check must not
/// have its own connection trimmed out from under it, or a slow probe would be
/// cut short.
///
/// The liveness probe is a FIND_NODE for the peer's own ID, not the DHT-level
/// ping message (which no runtime path calls). The verdict — request error, or
/// an empty answer on a table already holding `bucket_size` peers — is applied
/// by the caller in `node::events`, shared with peer admission.
///
/// A connect failure is folded in too, since a probe to a peer we cannot
/// reach fails the same way.
pub(crate) fn ping_and_evict_peers(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    threshold: Duration,
    concurrency: usize,
) {
    let now = tokio::time::Instant::now();
    let peers = routing_table_peer_ids(swarm);
    let capacity = if concurrency == 0 {
        peers.len().max(1)
    } else {
        concurrency
    };
    let mut started = 0usize;
    for peer in peers {
        // A peer queried within the grace window is skipped. A peer with no
        // recorded timestamp cannot exist here — admission writes one — but
        // treat a missing entry as "just added" rather than evicting it, the
        // same way a freshly inserted peer with a zero timestamp is treated.
        let fresh = state
            .last_query_at
            .get(&peer)
            .is_none_or(|t| now.duration_since(*t) <= threshold);
        if fresh {
            continue;
        }
        if started >= capacity {
            // At most `capacity` checks start now; the rest wait for the next
            // refresh cycle.
            break;
        }
        // A peer already being probed by `peer_found` would otherwise get a
        // second query for the same thing.
        if state.liveness_checks.values().any(|p| *p == peer)
            || state.lookup_checks.in_flight.values().any(|p| *p == peer)
        {
            continue;
        }
        let addrs = state.live_peer_addrs(&peer);
        let qid = swarm
            .behaviour_mut()
            .kad
            .lookup_check(peer, addrs, LIVENESS_TIMEOUT);
        state.liveness_checks.insert(qid, peer);
        started += 1;
    }
    if started > 0 {
        tracing::debug!(
            checked = started,
            capacity,
            table = routing_table_size(swarm),
            "routing table liveness check started"
        );
    }
}

/// Starts the next lookup of the per-CPL refresh pass, one at a time.
///
/// The pass walks CPLs `0 ..= min(max_common_prefix, 15)`, further capped to
/// `0 ..= refresh_cpl_limit` when that limit is nonzero, and **awaits** each
/// CPL's lookup. The actor cannot await a `Swarm` query, so the same loop is a
/// cursor in [`State`]:
///
/// * `cpl_refresh_cursor` — the CPL being processed;
/// * `cpl_refresh_max` — the pass's upper bound, snapshotted at its start so a
///   lookup completing mid-pass cannot move it;
/// * `cpl_refresh_extension` — set while walking the gap rule's look-ahead.
///
/// Each step skips a CPL refreshed within the interval; otherwise it runs a
/// closest-peers lookup for a random key in that CPL.
///
/// The gap rule runs after every *successful* step, whether or not a lookup
/// happened: when the CPL has no peers, the pass also refreshes
/// `cpl+1 ..= min(2*(cpl+1), last)` and then **ends**. That bound is what
/// stops a pass from walking into a far region the network does not populate.
///
/// Returns whether the pass is still running (a lookup is outstanding, or more
/// CPLs remain); `false` means it finished.
pub(crate) fn refresh_stale_cpl(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    refresh_interval: Duration,
    liveness_threshold: Duration,
    check_concurrency: usize,
) -> bool {
    // Liveness checks run at the head of every cycle, before the per-CPL pass,
    // for a tick and for both kinds of refresh request alike. The pass
    // **waits for every eviction to land** before the refresh lookup picks its
    // seeds.
    if !state.cpl_pass_started {
        state.cpl_pass_started = true;
        state.cpl_self_started = false;
        ping_and_evict_peers(swarm, state, liveness_threshold, check_concurrency);
    }
    if !state.cpl_self_started {
        // The actor cannot block; it waits for the probes to drain instead,
        // which is the same barrier. Each probe carries a 10 s timeout
        // (`LIVENESS_TIMEOUT`), so this cannot stall the pass.
        if !state.liveness_checks.is_empty() {
            return true;
        }
        state.cpl_self_started = true;
        // The pass starts with a self-query and awaits it before the per-CPL
        // loop.
        let key = swarm.local_peer_id().to_bytes();
        let qid = swarm.behaviour_mut().kad.get_closest_peers_k(key);
        state.cpl_refresh_self = Some(qid);
        // The self-query is bounded the same way as every refresh lookup.
        state.cpl_refresh_deadline = Some(tokio::time::Instant::now() + REFRESH_QUERY_TIMEOUT);
        return true;
    }
    if state.cpl_refresh_self.is_some() {
        return true;
    }
    if state.cpl_refresh_in_flight.is_some() {
        // Each CPL is awaited before the next one; stay pending until the
        // outstanding lookup reports back.
        return true;
    }
    // Start of the CPL loop: snapshot the refresh timestamps.
    //
    // The timestamps are read once, so a lookup completing mid-pass cannot
    // make a later CPL look fresh.
    if !state.cpl_pass_snapshot {
        state.cpl_pass_snapshot = true;
        let max = swarm.behaviour().kad.max_common_prefix();
        state.cpl_refresh_max = refresh_cpl_max(max, state.refresh_cpl_limit);
        state.cpl_pass_timestamps = (0..=state.cpl_refresh_max)
            .map(|cpl| state.cpl_refreshed_at.get(&cpl).copied())
            .collect();
    }

    let now = tokio::time::Instant::now();
    loop {
        let cpl = state.cpl_refresh_cursor;
        if let Some(end) = state.cpl_refresh_extension {
            if cpl > end {
                finish_cpl_pass(swarm, state);
                return false;
            }
        } else if cpl > state.cpl_refresh_max {
            finish_cpl_pass(swarm, state);
            return false;
        }

        // A CPL refreshed inside the interval is skipped; a forced pass
        // refreshes every CPL directly instead.
        let last_refreshed = state.cpl_pass_timestamps.get(cpl).copied().flatten();
        let stale = state.cpl_refresh_forced
            || last_refreshed.is_none_or(|t| now.duration_since(t) > refresh_interval);
        if !stale {
            // A skipped CPL still gets the gap rule applied.
            apply_gap_rule(swarm, state, cpl);
            state.cpl_refresh_cursor = cpl + 1;
            continue;
        }

        // The refresh lookup for a CPL runs closest-peers for a random key in
        // that CPL. An empty routing table is a lookup failure: an error step,
        // so the gap rule is skipped and the pass moves on. Starting a lookup
        // instead would just time out.
        let seeds = routing_table_size(swarm);
        if seeds == 0 {
            state.cpl_refresh_cursor = cpl + 1;
            continue;
        }

        let rng = rand::rng();
        let Some(key) = swarm.behaviour_mut().kad.gen_rand_peer_id(cpl, rng) else {
            // Random key generation cannot fail below the CPL cap; treat an
            // unexpected failure as an error step rather than looping.
            state.cpl_refresh_cursor = cpl + 1;
            continue;
        };
        let qid = swarm.behaviour_mut().kad.get_closest_peers_k(key);
        state.cpl_refresh_in_flight = Some((qid, cpl));
        // The lookup is bounded by `REFRESH_QUERY_TIMEOUT` and a deadline
        // counts as success: the lookup is abandoned and the pass moves on.
        state.cpl_refresh_deadline = Some(tokio::time::Instant::now() + REFRESH_QUERY_TIMEOUT);
        return true;
    }
}

/// Handles one finished CPL refresh plus the gap rule that follows it.
///
/// `succeeded` means the lookup completed without timing out. The CPL's
/// refresh time is reset only in that case, but a deadline counts as success,
/// so the gap rule runs either way.
pub(crate) fn cpl_refresh_finished(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    succeeded: bool,
) {
    let Some((_, cpl)) = state.cpl_refresh_in_flight.take() else {
        return;
    };
    state.cpl_refresh_deadline = None;
    state.cpl_refresh_cursor = cpl + 1;
    if succeeded {
        state
            .cpl_refreshed_at
            .insert(cpl, tokio::time::Instant::now());
    }
    apply_gap_rule(swarm, state, cpl);
}

/// The look-ahead after a CPL with no peers: refresh
/// `cpl+1 ..= min(2*(cpl+1), last)` and end the pass. It only applies in the
/// main loop, never while already walking the look-ahead.
fn apply_gap_rule(swarm: &mut Swarm<Behaviour>, state: &mut State, cpl: usize) {
    if state.cpl_refresh_extension.is_some() {
        return;
    }
    if swarm.behaviour_mut().kad.n_peers_for_cpl(cpl) != 0 {
        return;
    }
    let last = (2 * (cpl + 1)).min(state.cpl_refresh_max);
    state.cpl_refresh_extension = Some(last);
}

fn finish_cpl_pass(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    state.cpl_refresh_cursor = 0;
    state.cpl_refresh_extension = None;
    state.cpl_refresh_forced = false;
    state.cpl_pass_started = false;
    state.cpl_self_started = false;
    state.cpl_pass_snapshot = false;
    state.cpl_refresh_max = 0;
    state.cpl_pass_timestamps.clear();
    // The finished signal is emitted at the **end of the pass**, after every
    // CPL, not after the self-query. It has three effects: the counter
    // advances, the freeze timer starts once it hits two, and a node that was
    // still bootstrapping immediately asks for another refresh.
    let (was_bootstrapping, freeze_due) = swarm.behaviour_mut().kad.note_refresh_finished();
    if freeze_due {
        // A new bootstrap episode cancels the timer; the epoch lets the tick
        // notice that.
        state.rt_freeze_at = Some(tokio::time::Instant::now() + RT_FREEZE_TIMEOUT);
        state.rt_freeze_epoch = swarm.behaviour().kad.bootstrap_epoch();
    }
    if was_bootstrapping {
        // A non-forced request, so it is dropped when one is already running.
        request_refresh(state, false);
    }
}

/// The end of the self-query, the lookup the pass starts with. A **completed**
/// lookup resets the CPL of the local key; a timeout resets nothing but still
/// lets the pass continue, because a deadline counts as success.
pub(crate) fn query_for_self_finished(state: &mut State, self_key: &[u8], succeeded: bool) {
    if state.cpl_refresh_self.take().is_none() {
        return;
    }
    state.cpl_refresh_deadline = None;
    if succeeded {
        // A completed self lookup records the CPL of the local key.
        reset_cpl_refreshed(state, self_key);
    }
}

/// The deadline path for a refresh lookup: a timeout from our own deadline
/// counts as **success**, so the CPL is done, the gap rule still applies, and
/// the pass moves on. The CPL's refresh timestamp is *not* reset — only a
/// completed lookup does that.
pub(crate) fn cpl_refresh_timed_out(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    let Some((qid, cpl)) = state.cpl_refresh_in_flight.take() else {
        return;
    };
    state.cpl_refresh_deadline = None;
    state.cpl_refresh_cursor = cpl + 1;
    if let Some(mut q) = swarm.behaviour_mut().kad.query_mut(&qid) {
        q.finish();
    }
    apply_gap_rule(swarm, state, cpl);
}

/// Records that the CPL bucket containing `key` was just successfully
/// queried.
///
/// Called from every completed lookup. Without it, the per-CPL refresh pass
/// would re-query buckets a normal lookup just touched.
///
/// A CPL above `MAX_CPL_FOR_REFRESH` is not recorded at all: the refresh map
/// has no entry above the cap.
pub(crate) fn reset_cpl_refreshed(state: &mut State, key: &[u8]) {
    let cpl = common_prefix_len(&state.local_key_hashed, &sha256(key));
    if cpl > libp2p::kad::MAX_CPL_FOR_REFRESH {
        return;
    }
    state
        .cpl_refreshed_at
        .insert(cpl, tokio::time::Instant::now());
}

pub(crate) use super::keyspace::{common_prefix_len, sha256};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_cpl_limit_zero_and_positive_caps() {
        assert_eq!(refresh_cpl_max(10, 0), 10);
        assert_eq!(refresh_cpl_max(10, 4), 4);
        assert_eq!(
            refresh_cpl_max(3, 5),
            3,
            "a limit above max changes nothing"
        );
        assert_eq!(
            refresh_cpl_max(usize::MAX, 0),
            libp2p::kad::MAX_CPL_FOR_REFRESH,
            "the upstream cap still applies when the extension is off"
        );
        assert_eq!(
            refresh_cpl_max(usize::MAX, 1000),
            1000.min(libp2p::kad::MAX_CPL_FOR_REFRESH)
        );
    }
}
