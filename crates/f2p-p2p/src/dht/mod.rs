//! DHT operations.
//!
//! - `find` — peer lookup.
//! - `query` — lookup helpers (local lookup, follow-up phase).
//! - `bootstrap` — low-peer maintenance, routing-table seeding, and the
//!   shared routing-table readers.
//! - `refresh` — peer liveness eviction and the per-CPL refresh pass.
//! - `keyspace` — key hashing and common-prefix length.
//!
//! Peer admission (`peer_found`) and its lookup check live in this module:
//! they are core DHT behaviour rather than a named area of their own.

pub mod bootstrap_peers;
pub(crate) mod find;
pub(crate) mod query;

pub(crate) mod bootstrap;
pub(crate) mod keyspace;
pub(crate) mod persistence;
pub(crate) mod refresh;
pub(crate) mod table_view;

use std::collections::HashMap;
use std::time::Duration;

use libp2p::{
    PeerId, Swarm,
    kad::{QueryId, RoutingUpdate},
};

use crate::{behaviour::Behaviour, dht::bootstrap::routing_table_peer_ids, node::State};

/// State for the `peer_found` lookup check.
///
/// Admission to the routing table is gated on a live FIND_NODE probe, not
/// merely on identify having succeeded: a peer that was identified but whose
/// DHT handler is broken would otherwise occupy a slot that a working peer
/// could have used. The probe is asynchronous and capped in concurrency, so
/// its bookkeeping lives here rather than in a single call.
pub(crate) struct LookupCheckState {
    /// The probes in flight, keyed by query id, with the peer being probed.
    ///
    /// Needed only to map the asynchronously delivered answer back to its
    /// peer. There is deliberately no "already probed" set: deduplication
    /// happens through the useful-new-peer check — a peer that passed is in
    /// the routing table and is therefore not a useful new peer any more.
    pub(crate) in_flight: HashMap<QueryId, PeerId>,
    /// The number of probes that may run at once. Configured through
    /// `lookup_check_concurrency`; the default is 256.
    capacity: usize,
}

impl LookupCheckState {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            in_flight: HashMap::new(),
            // A zero capacity would silently lock every peer out of the
            // routing table, with only a `trace!` to show for it.
            capacity: capacity.max(1),
        }
    }

    pub(crate) fn has_capacity(&self) -> bool {
        self.in_flight.len() < self.capacity
    }
}

/// The lookup-check timeout.
///
/// The probe is bounded by this rather than by the 60 s `query_timeout`: a
/// peer gets ten seconds to answer a FIND_NODE for its own ID before it is
/// deemed not a usable routing-table member.
const LOOKUP_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Admits a peer to the routing table, minus the asynchronous probe.
///
/// The gates run in this order:
///   1. The useful-new-peer check: already present, or the bucket is full,
///      and the peer is not worth a probe.
///   2. The protocol check: the peer must advertise one of our DHT protocols.
///      Callers check that before calling — see `fix_low_peers` and the
///      identify arm.
///   3. Concurrency: with no free slot the peer is dropped outright, not
///      queued.
///
/// Returns the peer to probe, or `None` when any gate rejects it.
pub(crate) fn peer_found(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    peer: PeerId,
) -> Option<PeerId> {
    if !swarm.behaviour_mut().kad.useful_new_peer(&peer) {
        tracing::trace!(peer = %crate::short_peer_id(&peer), "peer admission: not a useful new peer");
        return None;
    }
    // A peer already being probed must not get a second probe: one probe per
    // peer is in flight, and a duplicate would also be wrong here.
    if state.lookup_checks.in_flight.values().any(|q| *q == peer) {
        return None;
    }
    if !state.lookup_checks.has_capacity() {
        tracing::trace!(peer = %crate::short_peer_id(&peer), "peer admission: no lookup-check capacity");
        return None;
    }
    Some(peer)
}

/// The lookup check passed, so the peer may enter the routing table.
///
/// Adding a peer has three outcomes: not added (nothing else happens), newly
/// added (fix the routing table if needed and release the refresh hold at
/// threshold), or already present (update its last successful outbound query
/// time).
///
/// The protect/tag pair comes **only** from the peer-added hook, which
/// runs when the peer actually enters the table. A peer the bucket refuses
/// (full and non-replaceable) therefore gets neither a connmgr entry nor a
/// refresh-hold release: a removal could never unwind a protection that was
/// never granted, so it would be pinned forever.
pub(crate) fn valid_peer_found(swarm: &mut Swarm<Behaviour>, state: &mut State, peer: PeerId) {
    let already_in_table = routing_table_peer_ids(swarm).contains(&peer);
    let addrs = state.live_peer_addrs(&peer);
    let mut inserted = false;
    let mut accepted = false;
    for addr in addrs {
        match swarm.behaviour_mut().kad.add_address(&peer, addr) {
            RoutingUpdate::Failed => {}
            // `Success` covers both "already present" and "newly inserted", so
            // the membership test above is what separates them.
            RoutingUpdate::Success | RoutingUpdate::Pending => {
                accepted = true;
                inserted |= !already_in_table;
            }
        }
    }
    if !accepted {
        tracing::debug!(peer = %crate::short_peer_id(&peer), "peer admission: routing table refused the peer");
        return;
    }
    if inserted {
        // The refresh hold is released from the add path, so a restore's hold
        // ends as soon as the table reaches `restore_threshold`.
        bootstrap::release_refresh_hold_at_threshold(swarm, state);
    }
    // Every insert stamps the last successful outbound query time as now, and
    // the already-present case above updates it too. Either way the peer has
    // now been successfully queried, which is what gives `ping_and_evict_peers`
    // a starting point: it cannot be due for a liveness check before it has
    // had one chance to be queried.
    state
        .last_query_at
        .insert(peer, tokio::time::Instant::now());
    if inserted {
        peer_added_to_connmgr(state, &peer);
    }
}

/// The peer-added hook: a peer that just entered the table is either protected
/// or tagged, so the connection manager keeps it instead of trimming it as an
/// unremarkable connection.
///
/// A peer within `PROTECTED_BUCKETS` is protected; any other is tagged with
/// `BASE_CONN_MGR_SCORE`.
///
/// Without this the DHT's own table members carry no tag at all, and the
/// connection manager would sort them into the "trim first" bucket — exactly
/// the peers a lookup depends on.
pub(crate) fn peer_added_to_connmgr(state: &mut State, peer: &PeerId) {
    let cpl = cpl_of(state, &peer.to_bytes());
    if cpl < PROTECTED_BUCKETS {
        state
            .protected
            .entry(*peer)
            .or_default()
            .insert(KBUCKET_TAG.to_string());
    } else {
        state
            .tagged
            .entry(*peer)
            .or_default()
            .insert(KBUCKET_TAG.to_string(), BASE_CONN_MGR_SCORE);
    }
}

/// The peer-removed hook: release both the protection and the tag, then ask
/// low-peer maintenance whether the table needs refilling.
///
/// The refill check is easy to miss: a removal can take the table below
/// `MIN_RT_REFRESH_THRESHOLD`, and it is what re-arms the probe pass that
/// refills the table.
pub(crate) fn peer_removed_from_connmgr(state: &mut State, peer: &PeerId) {
    if let Some(tags) = state.protected.get_mut(peer) {
        tags.remove(KBUCKET_TAG);
        if tags.is_empty() {
            state.protected.remove(peer);
        }
    }
    if let Some(tags) = state.tagged.get_mut(peer) {
        tags.remove(KBUCKET_TAG);
        if tags.is_empty() {
            state.tagged.remove(peer);
        }
    }
    // A non-blocking signal coalesced down to one low-peer maintenance pass:
    // the pending flag is a boolean, so repeated removals collapse into one
    // refill check.
    state.fix_low_peers_pending = true;
}

/// The tag used by both protection and tagging, so a removal can release
/// exactly what the add path took.
pub(crate) const KBUCKET_TAG: &str = "kbucket";

/// Peers this close to the local key (in CPL buckets) are protected rather
/// than merely tagged.
const PROTECTED_BUCKETS: usize = 2;

/// The connection-manager score given to routing-table peers outside the
/// protected buckets.
const BASE_CONN_MGR_SCORE: i32 = 5;

/// The CPL between the local key and the peer's own hashed ID, which is what
/// the peer-added hook compares against `PROTECTED_BUCKETS`.
fn cpl_of(state: &State, peer_bytes: &[u8]) -> usize {
    crate::dht::refresh::common_prefix_len(
        &state.local_key_hashed,
        &crate::dht::refresh::sha256(peer_bytes),
    )
}

/// Starts the probe for `peer`, the asynchronous half of peer admission.
pub(crate) fn start_lookup_check(swarm: &mut Swarm<Behaviour>, state: &mut State, peer: PeerId) {
    let addrs = state.live_peer_addrs(&peer);
    let qid = swarm
        .behaviour_mut()
        .kad
        .lookup_check(peer, addrs, LOOKUP_CHECK_TIMEOUT);
    state.lookup_checks.in_flight.insert(qid, peer);
}
