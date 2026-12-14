//! Routing-table bootstrap and low-peer maintenance.

use std::time::Duration;

use libp2p::{
    PeerId, Swarm,
    swarm::{ConnectionId, dial_opts::DialOpts},
};

use crate::{
    behaviour::Behaviour,
    dht::{self, peer_found, start_lookup_check},
    node::{SavedDial, SeedPhase, State},
};

/// How often low-peer maintenance (`fix_low_peers`) runs: every 2 minutes.
pub(crate) const FIX_LOW_PEERS_INTERVAL: Duration = Duration::from_secs(2 * 60);

/// A routing table with ten or fewer entries is treated as too sparse and
/// gets topped up by low-peer maintenance.
const MIN_RT_REFRESH_THRESHOLD: usize = 10;

/// How many saved peers are dialled concurrently while seeding the table.
const SEED_DIAL_CONCURRENCY: usize = 16;

/// A dial frees its concurrency slot this long after starting, while the dial
/// itself keeps running.
const SEED_DIAL_SOFT_TIMEOUT: Duration = Duration::from_secs(2);

/// One saved peer's dial budget, and the point past which a sweep with no
/// success gives up.
const SEED_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest a sweep waits before releasing the refresh hold.
const SEED_FALLBACK_DELAY: Duration = Duration::from_secs(20);

/// Seeds an empty routing table: configured bootstrap peers first, then the
/// peers saved in the routing-table snapshot.
///
/// With the default order, the bootstrap peers are dialled first, serially in
/// random order, and success is reported once
/// `min(MAX_N_BOOTSTRAPPERS, len)` of them connected; only when that fails
/// does the sweep of saved peers run. A single stale or misbehaving peer must
/// not decide the node's view of the network. Dialling every configured seed
/// at once instead opens one connection per seed even when two would do, a
/// straight connection-count and traffic overhead.
///
/// The actor cannot await a dial, so the bootstrap queue is advanced by
/// [`seed_dial_outcome`] from the swarm's own events, and the saved sweep's
/// timeouts by [`on_seed_tick`].
pub(crate) fn seed_empty_routing_table(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    if routing_table_size(swarm) > 0 {
        return;
    }
    // Seeding runs synchronously inside low-peer maintenance, so a second run
    // cannot overlap the first.
    if state.seeding.active {
        return;
    }
    begin_bootstrap_phase(state);
    if state.seeding.active {
        dial_next_seed(swarm, state);
    }
}

/// Prepares the bootstrap phase.
///
/// An empty bootstrap list is a failure without any dial, which turns
/// straight into the saved sweep, so an empty list falls through here too.
fn begin_bootstrap_phase(state: &mut State) {
    let mut queue: Vec<PeerId> = state.seeds.iter().copied().collect();
    // The dial order must not be decided by whichever seed the caller
    // happened to add first.
    shuffle(&mut queue);
    // Success needs `min(MAX_N_BOOTSTRAPPERS, len(queue))` dials; the count
    // is local to the bootstrap phase and never carries into the sweep.
    state.seeding.want = crate::node::MAX_N_BOOTSTRAPPERS.min(queue.len());
    state.seeding.found = 0;
    state.seeding.phase = SeedPhase::Bootstrap;
    if queue.is_empty() {
        begin_saved_phase(state);
        return;
    }
    state.seeding.queue = queue;
    state.seeding.active = true;
}

/// Starts the sweep over the snapshot's saved peers.
///
/// The sweep takes the refresh hold and is the only phase that does, so a run
/// with no snapshot — or whose bootstrappers already succeeded — never holds.
/// Saved peers are dialled through 16 concurrent slots; the hold ends when
/// the sweep finishes or `SEED_FALLBACK_DELAY` passes.
fn begin_saved_phase(state: &mut State) {
    let queue = dht::persistence::saved_seeds(state.rt_snapshot.as_ref(), &state.seeds);
    if queue.is_empty() {
        // A sweep returns without taking the hold when there is nothing to
        // dial; under the default order the fallback list is nil.
        state.seeding.active = false;
        return;
    }
    state.seeding.phase = SeedPhase::Saved;
    state.seeding.active = true;
    state.seeding.refresh_held = true;
    let saved = &mut state.seeding.saved;
    saved.pending = queue;
    saved.in_flight.clear();
    saved.answered = 0;
    saved.completed = 0;
    saved.started = Some(tokio::time::Instant::now());
    saved.cancelled = false;
    saved.done = false;
    saved.hold_released = false;
}

/// Dials the next bootstrap seed serially, skipping peers that are already
/// connected or have no known address; a dial failure is the same skip.
fn dial_next_seed(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    while let Some(peer) = state.seeding.queue.pop() {
        // A successful dial counts toward `want`; a peer that is already
        // connected answers the call the same way, since connecting succeeds
        // without dialling.
        if swarm.is_connected(&peer) {
            if state.seeding.bootstrap_connected() {
                return;
            }
            continue;
        }
        let mut addrs = state.live_peer_addrs(&peer);
        if addrs.is_empty() {
            continue;
        }
        // Every outbound dial refuses an address that is on backoff; seed
        // dials get the same treatment.
        addrs.retain(|a| !state.dial_backoff.backoff(peer, a));
        if addrs.is_empty() {
            continue;
        }
        let opts = DialOpts::peer_id(peer).addresses(addrs.clone()).build();
        let connection_id = opts.connection_id();
        match swarm.dial(opts) {
            Ok(()) => {
                state.dial_addrs.insert(connection_id, addrs);
                state.seeding.in_flight = Some((peer, connection_id));
                return;
            }
            Err(e) => {
                // Log the failure and move on to the next seed.
                tracing::debug!(peer = %crate::short_peer_id(&peer), error = %e, "bootstrap seed dial failed");
            }
        }
    }
    // The whole list was tried without reaching `want`: the bootstrap phase
    // failed, so the run moves on to the saved sweep.
    finish_bootstrap_phase(state);
}

/// The bootstrap phase failed: fall through to the saved sweep. A run with no
/// snapshot ends here.
fn finish_bootstrap_phase(state: &mut State) {
    state.seeding.queue.clear();
    state.seeding.in_flight = None;
    begin_saved_phase(state);
}

/// Advance the seed queue from a dial's outcome. Called from
/// `ConnectionEstablished` (success) and `OutgoingConnectionError` (failure),
/// which is what lets the actor stay synchronous.
pub(crate) fn seed_dial_outcome(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    connection_id: ConnectionId,
    success: bool,
) {
    if state.seeding.phase == SeedPhase::Saved {
        saved_dial_outcome(state, connection_id, success);
        return;
    }
    let Some((peer, id)) = state.seeding.in_flight else {
        return;
    };
    if id != connection_id {
        return;
    }
    state.seeding.in_flight = None;
    if success {
        if state.seeding.bootstrap_connected() {
            // The bootstrap phase succeeded: the sweep is skipped.
            return;
        }
    } else {
        tracing::debug!(peer = %crate::short_peer_id(&peer), "bootstrap seed dial failed");
    }
    dial_next_seed(swarm, state);
}

/// Handles one saved peer's dial returning.
fn saved_dial_outcome(state: &mut State, connection_id: ConnectionId, success: bool) {
    let saved = &mut state.seeding.saved;
    let Some(_dial) = saved.in_flight.remove(&connection_id) else {
        return;
    };
    if success {
        saved.answered += 1;
    }
    saved.completed += 1;
    check_sweep_cancel(state);
    finish_sweep_if_done(state);
}

/// The give-up rule: once `2*SEED_DIAL_CONCURRENCY` dials have completed
/// without a single success, and `SEED_DIAL_TIMEOUT` has passed, the node is
/// offline or the saved peers are long gone, so the sweep is cancelled.
fn check_sweep_cancel(state: &mut State) {
    let now = tokio::time::Instant::now();
    let saved = &mut state.seeding.saved;
    if saved.completed >= 2 * SEED_DIAL_CONCURRENCY
        && saved.answered == 0
        && saved
            .started
            .is_some_and(|t| now.duration_since(t) >= SEED_DIAL_TIMEOUT)
    {
        saved.cancelled = true;
    }
}

/// Releases the hold and ends the run once the sweep is done.
///
/// A cancelled sweep abandons the peers it has not dialled and waits only for
/// the dials already started. So a cancelled sweep is complete as soon as its
/// in-flight dials drain — the remaining `pending` peers are never dialled
/// and must not keep the run alive.
fn finish_sweep_if_done(state: &mut State) {
    let (done, released) = {
        let saved = &mut state.seeding.saved;
        let done = saved.in_flight.is_empty() && (saved.pending.is_empty() || saved.cancelled);
        saved.done = done;
        let released = saved.hold_released;
        (done, released)
    };
    if !done {
        return;
    }
    if !released {
        state.seeding.saved.hold_released = true;
        release_refresh_hold(state);
    }
    state.seeding.active = false;
}

/// One tick of the saved sweep: starts dials and runs the fallback timer.
///
/// The actor cannot run the sweep on its own goroutine, so each tick starts
/// whatever dials fit the 16 slots, expires dials past `SEED_DIAL_TIMEOUT`,
/// and releases the hold when the sweep finished or the 20 s deadline passed.
pub(crate) fn on_seed_tick(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    if !state.seeding.active || state.seeding.phase != SeedPhase::Saved {
        return;
    }
    let now = tokio::time::Instant::now();
    let Some(started) = state.seeding.saved.started else {
        return;
    };

    // A dial frees its slot after the soft timeout while the dial keeps
    // going.
    {
        let saved = &mut state.seeding.saved;
        for dial in saved.in_flight.values_mut() {
            if !dial.slot_released && now.duration_since(dial.started) >= SEED_DIAL_SOFT_TIMEOUT {
                dial.slot_released = true;
            }
        }
    }
    // A dial past `SEED_DIAL_TIMEOUT` is over: the timeout cancels it and it
    // counts as completed.
    let expired: Vec<ConnectionId> = state
        .seeding
        .saved
        .in_flight
        .iter()
        .filter(|(_, d)| now.duration_since(d.started) >= SEED_DIAL_TIMEOUT)
        .map(|(id, _)| *id)
        .collect();
    for id in expired {
        if let Some(dial) = state.seeding.saved.in_flight.remove(&id) {
            tracing::debug!(peer = %crate::short_peer_id(&dial.peer), "saved peer dial timed out");
            state.seeding.saved.completed += 1;
        }
    }
    check_sweep_cancel(state);
    finish_sweep_if_done(state);
    if !state.seeding.active {
        return;
    }

    // The sweep deadline: the hold is released even while dials are still
    // running; completion still waits for them.
    if now.duration_since(started) >= SEED_FALLBACK_DELAY && !state.seeding.saved.hold_released {
        state.seeding.saved.hold_released = true;
        release_refresh_hold(state);
    }

    // Start dials into free slots. A slot is free again after
    // `SEED_DIAL_SOFT_TIMEOUT`, so `occupied` counts only dials that still
    // hold one.
    let occupied = state
        .seeding
        .saved
        .in_flight
        .values()
        .filter(|d| !d.slot_released)
        .count();
    let mut started_any = 0usize;
    while started_any < SEED_DIAL_CONCURRENCY.saturating_sub(occupied) {
        if state.seeding.saved.cancelled {
            break;
        }
        let Some(info) = state.seeding.saved.pending.pop() else {
            break;
        };
        let peer = info.peer_id;
        match start_saved_dial(swarm, state, &info) {
            Some(id) => {
                state.seeding.saved.in_flight.insert(
                    id,
                    SavedDial {
                        peer,
                        started: tokio::time::Instant::now(),
                        slot_released: false,
                    },
                );
                started_any += 1;
            }
            None => {
                // A dial that failed at once counts as completed without an
                // answer; an already-connected peer was counted as answered
                // inside `start_saved_dial`.
            }
        }
    }
    finish_sweep_if_done(state);
}

/// Starts one saved peer's dial.
///
/// Returns the connection id when a dial is in flight. A peer that is already
/// connected answers without a dial, as in the bootstrap phase; one with no
/// known address fails like any dial without a usable address.
fn start_saved_dial(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    info: &crate::peer_info::PeerInfo,
) -> Option<ConnectionId> {
    let peer = info.peer_id;
    if swarm.is_connected(&peer) {
        let saved = &mut state.seeding.saved;
        saved.answered += 1;
        saved.completed += 1;
        return None;
    }
    // Dials use the addresses stored in the snapshot, which is what makes a
    // restore independent of the peerstore that a fresh process starts with.
    // A snapshot entry without addresses is a dial failure — `snapshot_peers`
    // never stores one, so this is only a guard against a hand-edited file.
    let mut addrs = info.addrs.clone();
    if addrs.is_empty() {
        state.seeding.saved.completed += 1;
        return None;
    }
    // Same backoff gate as every other dial.
    addrs.retain(|a| !state.dial_backoff.backoff(peer, a));
    if addrs.is_empty() {
        state.seeding.saved.completed += 1;
        return None;
    }
    let opts = DialOpts::peer_id(peer).addresses(addrs.clone()).build();
    let connection_id = opts.connection_id();
    match swarm.dial(opts) {
        Ok(()) => {
            state.dial_addrs.insert(connection_id, addrs);
            Some(connection_id)
        }
        Err(e) => {
            tracing::debug!(peer = %crate::short_peer_id(&peer), error = %e, "saved peer dial failed");
            state.seeding.saved.completed += 1;
            None
        }
    }
}

/// Ends the hold and starts the refresh it held back.
///
/// The release is a one-shot: a second call returns without doing anything.
/// Auto-refresh is on by default, so the release always starts the refresh —
/// but the deferred-request flag still matters: a refresh request that
/// arrived while the hold was up must be cleared by the release rather than
/// by a later unrelated refresh.
///
/// The refresh started here is queued, not fire-and-forget, so the pass
/// cannot be dropped the way an ordinary trigger can.
fn release_refresh_hold(state: &mut State) {
    if !state.seeding.refresh_held {
        return;
    }
    state.seeding.refresh_held = false;
    let _deferred = std::mem::replace(&mut state.seeding.refresh_deferred, false);
    crate::dht::refresh::request_refresh_waiting(state, false);
}

/// Called for every peer that enters the table; ends the hold once the table
/// is broad enough to refresh from.
pub(crate) fn release_refresh_hold_at_threshold(swarm: &mut Swarm<Behaviour>, state: &mut State) {
    if state.seeding.refresh_held
        && routing_table_size(swarm) >= dht::persistence::restore_threshold(state.dht_alpha)
    {
        release_refresh_hold(state);
    }
}

/// Shuffles the dial order so it is not decided by whichever seed the caller
/// happened to add first.
fn shuffle(peers: &mut [PeerId]) {
    use rand::seq::SliceRandom;
    peers.shuffle(&mut rand::rng());
}

/// Low-peer maintenance.
///
/// With ten or fewer routing-table entries, `peer_found` runs for every
/// currently connected peer and a bootstrap is kicked off; with a larger
/// table it does nothing at all. That early return is what keeps steady-state
/// maintenance traffic at zero.
///
/// `peer_found` is what runs here, not a direct insert: a peer still has to
/// pass the useful-new-peer and DHT-protocol gates plus the lookup check
/// before it lands in the table. Calling `kad.add_address` outright would
/// admit a peer the probe has not vouched for.
///
/// Returns whether the table has any entries, the gate before a refresh is
/// requested.
pub(crate) fn fix_low_peers(swarm: &mut Swarm<Behaviour>, state: &mut State) -> bool {
    if routing_table_size(swarm) > MIN_RT_REFRESH_THRESHOLD {
        return false;
    }
    let peers: Vec<PeerId> = swarm.connected_peers().cloned().collect();
    // A routing-table candidate must advertise the DHT protocol. This crate
    // records it from identify in `dht_peers`, so a connected peer that never
    // advertised the DHT is not probed — `peer_found` returns at the same
    // gate.
    for p in peers {
        if !state.dht_peers.contains(&p) {
            continue;
        }
        if let Some(peer) = peer_found(swarm, state, p) {
            start_lookup_check(swarm, state, peer);
        }
    }
    // The table is seeded from the configured bootstrap peers when it is
    // still empty. The probes started above are asynchronous, so the table
    // can still be empty here even when connected DHT peers exist; seeding
    // runs in exactly that case, from the same configured bootstrap list.
    seed_empty_routing_table(swarm, state);
    routing_table_size(swarm) > 0
}

pub(crate) use super::table_view::{routing_table_peer_ids, routing_table_size};
