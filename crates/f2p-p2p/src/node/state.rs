//! The actor's state: the DHT fields plus the host-level bookkeeping the node
//! keeps beside them.

use std::collections::HashMap;

use libp2p::{Multiaddr, PeerId, kad::QueryId};
use tokio::sync::oneshot;

use crate::{autorelay::AutoRelay, dht, error::Error, node::seeding::Seeding};

use super::{DialMap, QueryMap};

/// A relay limit waiting for its circuit connection, with the receipt time so
/// abandoned entries can expire instead of being matched to a later circuit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingRelayLimit {
    pub(crate) limit: Option<RelayLimit>,
    pub(crate) at: tokio::time::Instant,
}

/// One relay-imposed circuit limit: the duration and data budget a relay may
/// impose on a circuit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RelayLimit {
    pub(crate) duration: Option<std::time::Duration>,
    pub(crate) data_in_bytes: Option<u64>,
}

/// One peerstore address with a per-address TTL: an expiry is stored with every
/// address. `None` is the permanent TTL.
#[derive(Debug, Clone)]
pub(crate) struct AddrEntry {
    pub(crate) addr: Multiaddr,
    pub(crate) expires_at: Option<tokio::time::Instant>,
}

/// One live connection's actor-side record, the source of [`crate::ConnInfo`].
#[derive(Debug, Clone)]
pub(crate) struct ConnRecord {
    pub(crate) peer: PeerId,
    /// Whether the circuit transport carried the connection.
    pub(crate) relayed: bool,
    /// The relay imposed a limit on this circuit.
    ///
    /// `false` for a direct connection, and also for a circuit whose relay
    /// imposed no limit. Distinct from `relayed`.
    pub(crate) limited: bool,
    /// The limit's values when `limited` is set.
    pub(crate) limit: Option<RelayLimit>,
    pub(crate) direction: crate::conn_info::ConnDirection,
    /// The connection's remote multiaddr, **not** stripped of a trailing
    /// `/p2p/<peer>`: an inbound circuit's raw value is exactly that bare peer
    /// component, and stripping it would leave an empty multiaddr.
    pub(crate) remote: Multiaddr,
    /// The connection's local multiaddr; `None` for outbound, where no local
    /// socket address is exposed.
    pub(crate) local: Option<Multiaddr>,
    pub(crate) opened: std::time::SystemTime,
}

impl ConnRecord {
    pub(crate) fn transport(&self) -> String {
        // An outbound connection's dialled address names its transport; an
        // inbound one has the listener's local address. Either way the address
        // that carries the transport protocols is the one to read.
        crate::conn_info::transport_name(
            self.relayed,
            Some(self.local.as_ref().unwrap_or(&self.remote)),
        )
    }
}

pub(crate) struct State {
    pub(crate) pending_queries: QueryMap,
    pub(crate) pending_dials: DialMap,
    /// Callers waiting on a dial **this actor did not start**.
    ///
    /// Concurrent dials to one peer are serialised, so a second caller waits
    /// for the in-flight attempt instead of failing. `Swarm::dial` does the
    /// opposite under the default `PeerCondition::DisconnectedAndNotDialing`:
    /// it returns `DialPeerConditionFalse` immediately. The kad behaviour
    /// starts lookups' dials itself (`ToSwarm::Dial`), so those attempts never
    /// reach `pending_dials` and a follow-up `connect` for the same peer would
    /// fail without waiting — for exactly the peers the follow-up relies on.
    ///
    /// A waiter parked here is answered by `ConnectionEstablished` for the peer,
    /// or by `OutgoingConnectionError` once the swarm reports no dial remains.
    pub(crate) peer_dial_waiters: HashMap<PeerId, Vec<oneshot::Sender<Result<(), Error>>>>,
    /// The self lookup runs as fire-and-forget: its only purpose is to make the
    /// local node known to the k closest peers. The reply is answered when the
    /// query finishes so a caller can wait for it, but nothing depends on the
    /// result.
    ///
    /// Keyed by query id rather than held in a single slot: two concurrent
    /// `refresh_self()` calls (a common startup pattern) would otherwise make
    /// the second overwrite the first and drop its reply sender, which the
    /// first caller observes as `Error::Closed`.
    pub(crate) pending_self_refresh: HashMap<QueryId, oneshot::Sender<Result<(), Error>>>,
    /// The peerstore the DHT writes discovered addresses into, and from which
    /// `find_peer` reads them back. Every address is recorded here: from
    /// identify, from router-reported lookups, or from explicit `add_address`
    /// calls.
    pub(crate) peerstore: HashMap<PeerId, Vec<AddrEntry>>,
    /// The connection manager's tags: `tag_peer(peer, tag, weight)` calls,
    /// keyed by peer then tag. The sum of a peer's tag values decides its trim
    /// order; a tag is not protection on its own.
    pub(crate) tagged: HashMap<PeerId, HashMap<String, i32>>,
    /// Protected peers: a peer listed here is never trimmed. The DHT protects
    /// its two closest buckets, and AutoRelay protects its relays.
    pub(crate) protected: HashMap<PeerId, std::collections::HashSet<String>>,
    /// When each peer's first connection was established, used to order
    /// trimming. The conn manager trims the youngest untagged connections
    /// first (the grace period protects the newest ones entirely).
    pub(crate) connected_since: HashMap<PeerId, tokio::time::Instant>,
    /// Live connections per peer: `(connection id, is_inbound)`.
    ///
    /// The conn manager counts and closes **connections**, not peers, and needs
    /// each connection's direction for its trim sort. The `Swarm` exposes
    /// `connected_peers()` and `close_connection(id)`, so the actor has to keep
    /// the per-peer connection set itself.
    pub(crate) peer_conns: HashMap<PeerId, Vec<(libp2p::swarm::ConnectionId, bool)>>,
    /// Open-stream totals per **connection**, shared with every
    /// [`crate::Stream`].
    ///
    /// The trim sort compares the stream count summed over a peer's
    /// connections, while per-connection stats report one connection's count.
    /// Keying by connection serves both.
    pub(crate) stream_counts:
        std::sync::Arc<std::sync::Mutex<HashMap<libp2p::swarm::ConnectionId, usize>>>,
    /// Relay limits awaiting the connection they belong to.
    ///
    /// The limit and the connection arrive on separate events: the transport
    /// hands the connection to the swarm, and the limit arrives on a
    /// `libp2p-relay` event (`Event::OutboundCircuitEstablished`, patched to
    /// carry `dst_peer_id`). The two are paired on the next
    /// `ConnectionEstablished` for that peer, then removed.
    ///
    /// Keyed by peer and direction so an inbound and an outbound circuit for
    /// the same peer cannot exchange limits. Entries carry their receipt time
    /// and expire if a circuit upgrade never completes.
    pub(crate) pending_relay_limits:
        HashMap<(PeerId, crate::conn_info::ConnDirection), Vec<PendingRelayLimit>>,
    /// Per live connection: everything [`crate::ConnInfo`] reports, keyed by
    /// the swarm's connection id.
    ///
    /// `remote` is the connection's remote multiaddr, which the routing-table
    /// snapshot moves to the front of a peer's address list. It is kept per
    /// connection so two connections to the same peer cannot erase each other's
    /// entry.
    ///
    /// `relayed` marks a connection carried by the relay client transport.
    /// The swarm does not expose the relay limit as a connection fact, so
    /// `ConnectedPoint::is_relayed()` is the source: for a listener it checks
    /// `local_addr` and for a dialer the dialed address. Testing the remote
    /// address instead does **not** work: an inbound relayed connection has
    /// `send_back_addr = /p2p/<src peer>` only — the `/p2p-circuit` marker is
    /// in `local_addr`.
    ///
    /// `local` is `Some` only for inbound connections: a dialer carries no
    /// local socket address.
    ///
    /// `opened` is the connection's open time, taken when the swarm reported
    /// the connection established.
    pub(crate) conns: HashMap<libp2p::swarm::ConnectionId, ConnRecord>,
    /// AutoRelay state, present only when the node was built with a peer source
    /// for AutoRelay.
    pub(crate) autorelay: Option<AutoRelay>,
    /// Refresh timestamps, keyed by CPL, for the routing-table auto-refresh
    /// interval.
    ///
    /// A refresh pass first runs the self lookup, then refreshes every CPL
    /// whose bucket has not been touched inside the refresh interval. Without
    /// this the far buckets of the table go stale and cold lookups lose the
    /// peers that would have answered in one hop.
    pub(crate) cpl_refreshed_at: HashMap<usize, tokio::time::Instant>,
    /// Whether the actor already ran the per-CPL pass for the current
    /// `refresh_timer` tick. The timer fires once; the pass may need several
    /// ticks because each one starts at most one lookup.
    pub(crate) cpl_refresh_pending: bool,
    /// A pass was requested while one is running, so another full pass must
    /// follow.
    ///
    /// The non-blocking variant (what `request_refresh` uses) is dropped in
    /// that case; a blocking refresh is not.
    pub(crate) refresh_requested: bool,
    pub(crate) refresh_requested_forced: bool,
    /// Callers of [`Command::RefreshRoutingTable`] / [`Command::ForceRefresh`]
    /// waiting for the pass that satisfies them.
    ///
    /// `refresh_waiters` belong to the next pass; `pass_waiters` belong to the
    /// one currently running and are resolved when it ends.
    pub(crate) refresh_waiters: Vec<tokio::sync::oneshot::Sender<Result<(), Error>>>,
    pub(crate) pass_waiters: Vec<tokio::sync::oneshot::Sender<Result<(), Error>>>,
    /// The CPL lookup currently in flight, if any: the query id and the CPL it
    /// was started for, so its answer can advance the pass and reset exactly
    /// that CPL's timestamp.
    ///
    /// Each refresh lookup is awaited before the next starts, so at most one
    /// refresh query is outstanding. Starting one per tick would instead pile
    /// up overlapping lookups for the same region of the keyspace.
    pub(crate) cpl_refresh_in_flight: Option<(QueryId, usize)>,
    /// The self lookup, the first act of every refresh pass. The pass waits for
    /// it before the CPL loop, so it is tracked apart from
    /// `cpl_refresh_in_flight`.
    pub(crate) cpl_refresh_self: Option<QueryId>,
    /// Whether the current pass has started, and whether it already snapshotted
    /// the tracked CPLs.
    pub(crate) cpl_pass_started: bool,
    pub(crate) cpl_pass_snapshot: bool,
    /// Whether the pass's self lookup has been started.
    ///
    /// A liveness sweep runs **synchronously** at the head of every cycle and
    /// the pass waits for it to finish before the refresh lookup picks its
    /// seeds. The actor cannot block, so the pass waits for `liveness_checks`
    /// to empty before starting the self lookup, which needs this flag to tell
    /// "not started yet" from "already done".
    pub(crate) cpl_self_started: bool,
    /// The pass's copy of the per-CPL refresh timestamps, indexed by CPL.
    ///
    /// The slice is built once at the start of the pass, and the eligibility
    /// check reads its CPL from it, so a lookup that completes in the middle of
    /// a pass cannot make a later CPL look freshly refreshed.
    pub(crate) cpl_pass_timestamps: Vec<Option<tokio::time::Instant>>,
    /// The refresh lookup timeout (10 s): one refresh lookup may run for ten
    /// seconds, after which the manager moves on.
    pub(crate) cpl_refresh_deadline: Option<tokio::time::Instant>,
    /// The CPL the current per-CPL pass is processing, and the pass's snapshot
    /// of the tracked CPL bounds.
    ///
    /// A refresh pass is a synchronous loop over a freshly built timestamp
    /// slice; the actor has to turn that into ticks, so the loop's position
    /// lives here. See [`crate::dht::refresh::refresh_stale_cpl`].
    pub(crate) cpl_refresh_cursor: usize,
    pub(crate) cpl_refresh_max: usize,
    /// Extension: cap the per-refresh CPL walk at `0..=N`, where CPL 0 is the
    /// farthest bucket; `0` = no cap. Applies to forced and periodic passes.
    pub(crate) refresh_cpl_limit: usize,
    /// Set while walking the gap rule's look-ahead range: its inclusive upper
    /// bound, if any.
    pub(crate) cpl_refresh_extension: Option<usize>,
    /// Whether the current pass is a forced refresh: every CPL is refreshed
    /// regardless of `cpl_refreshed_at`. The manager runs one such pass at
    /// startup.
    ///
    /// The periodic tick and `request_refresh` start a **non-forced** pass,
    /// which goes through the eligibility check and skips CPLs touched inside
    /// the interval.
    pub(crate) cpl_refresh_forced: bool,
    /// Whether the DHT mode follows reachability (automatic mode) rather than
    /// being pinned by configuration (server mode).
    pub(crate) dht_auto: bool,
    /// `Sha256(local_peer_id.to_bytes())`, i.e. the local key's position in
    /// the DHT keyspace (`kad::kbucket::Key<PeerId>` hashes the same way). Used
    /// to compute the CPL a lookup belongs to.
    pub(crate) local_key_hashed: [u8; 32],
    /// The peers the caller seeded through [`Command::AddAddress`], i.e. the
    /// configured bootstrap peers.
    ///
    /// They are dialled when the routing table is empty; they enter the table
    /// the normal way, after identify and a passing lookup check. Without this
    /// a fresh node has no seed for its first self-lookup, because addresses
    /// are no longer written straight into the routing table.
    pub(crate) seeds: std::collections::HashSet<PeerId>,
    /// Peers observed to advertise one of this node's DHT protocols.
    ///
    /// This is what stops `fix_low_peers` from probing peers that never claimed
    /// the DHT at all. identify's protocol list is recorded here.
    pub(crate) dht_peers: std::collections::HashSet<PeerId>,
    /// The routing-table seeding state machine.
    ///
    /// Dial bootstrap peers one at a time in random order until
    /// `min(MAX_N_BOOTSTRAPPERS, len(bootstrap))` connect. This avoids opening
    /// connections to every seed. `ConnectionEstablished` and
    /// `OutgoingConnectionError` advance the queue without blocking the actor.
    /// Saved peers are a fallback if bootstrapping fails.
    pub(crate) seeding: Seeding,
    /// The routing table as last saved, and where a restore reads its seeds
    /// from.
    ///
    /// It is kept in memory, which is the same lifetime the default in-memory
    /// datastore gives it. What it buys is the case a phone hits: the radio
    /// drops, every connection dies, the routing table empties, and the next
    /// low-peer pass has saved peers to redial instead of starting from the
    /// bootstrap peers again.
    pub(crate) rt_snapshot: Option<dht::persistence::Snapshot>,
    /// The lookup concurrency (α), needed by the restore-threshold check
    /// without threading `Maintenance` through every helper.
    pub(crate) dht_alpha: usize,
    /// A refresh tick arrived while a pass was running.
    ///
    /// The tick source has a one-slot buffer: the tick that lands during a pass
    /// is buffered and produces exactly one more cycle afterwards, and any
    /// further ticks are dropped while the buffer is full. This flag is that
    /// one-slot buffer.
    pub(crate) refresh_tick_queued: bool,
    /// Deadline for clearing the replaceable flag on every routing-table
    /// entry.
    ///
    /// A one-minute timer is armed when the **second** refresh finishes, and
    /// the timer clears the `replaceable` flag on every routing table entry.
    /// Until then a full bucket may still evict one of those peers to make
    /// room.
    pub(crate) rt_freeze_at: Option<tokio::time::Instant>,
    /// The behaviour's bootstrap-window epoch when `rt_freeze_at` was armed.
    ///
    /// The freeze timer is cancelled when the table becomes empty. The actor
    /// cannot reach into the behaviour's timer, so it compares epochs on every
    /// tick and drops its own deadline when a new bootstrap episode began.
    pub(crate) rt_freeze_epoch: u32,
    /// The fix-low-peers signal, a non-blocking coalescing flag.
    ///
    /// Every peer that enters the table requests a fix-low-peers pass. A
    /// one-slot signal means N simultaneous admissions become at most one pass.
    /// Running the probe synchronously per admission instead makes the table
    /// feed itself: every admission probes every connected peer, every probe
    /// that answers is admitted, and every admission starts another self
    /// lookup.
    pub(crate) fix_low_peers_pending: bool,
    /// The `peer_found` lookup-check state.
    ///
    /// A peer is admitted to the routing table only after it answers a
    /// FIND_NODE for its own ID: usefulness gate → DHT-peer gate → concurrency
    /// slot → 10 s lookup check → final admission. This holds the probes in
    /// flight so their answers can be mapped back to the peer.
    pub(crate) lookup_checks: dht::LookupCheckState,
    /// When each routing-table peer last answered **us**, which the liveness
    /// sweep reads to decide whether a peer is due for a check.
    ///
    /// The timestamp is initialised when the peer is added, so an entry is
    /// fresh from the moment it passes its lookup check, and written again on
    /// every later successful outbound query.
    pub(crate) last_query_at: HashMap<PeerId, tokio::time::Instant>,
    /// The liveness checks started by the liveness sweep, which are plain
    /// lookup-check probes. Answers are matched by query id here so a failure
    /// can evict the peer.
    pub(crate) liveness_checks: HashMap<QueryId, PeerId>,
    /// Per-peer, per-address dial backoff. The swarm has no equivalent, so the
    /// actor applies it around `Swarm::dial` — see [`crate::backoff`].
    pub(crate) dial_backoff: crate::backoff::DialBackoff,
    /// The addresses each in-flight dial carried, keyed by connection id.
    /// Backoff is added per address when one fails, and the failure is reported
    /// once per dial, so the actor has to remember what to attribute it to.
    pub(crate) dial_addrs: HashMap<libp2p::swarm::ConnectionId, Vec<Multiaddr>>,
    /// The AutoNAT service's enable/disable control; `None` when the NAT
    /// service option was not set.
    pub(crate) nat_enabled: Option<tokio::sync::mpsc::Sender<bool>>,
    /// The NAT task's input channel and the mapping table it publishes.
    /// `None` when the port-mapping option was not set.
    pub(crate) nat: Option<crate::nat::task::NatChannel>,
    /// The AutoNAT server set and per-peer throttle: shared with the client
    /// path and fed by identify/connection events.
    pub(crate) autonat_v2: Option<std::sync::Arc<crate::autonat_v2::AutoNat>>,
    /// Peers whose identify exchange advertised `/libp2p/autonat/2/dial-request`,
    /// i.e. the peerstore half of the AutoNAT peer-update check. Kept apart
    /// from the `AutoNat` server set because the pair (protocols, connectedness)
    /// is re-evaluated on every connection event.
    pub(crate) autonat_servers: std::collections::HashSet<PeerId>,
    /// The confirmed-address sets the tracker publishes, present only with
    /// AutoNATv2.
    pub(crate) confirmed: Option<crate::autonat_v2::SharedConfirmed>,
    /// The last local reachability change, which the dialable-address
    /// computation reads in the v1-only branch.
    pub(crate) host_reachability: crate::autonat_v2::Reachability,
    /// The operator's addresses, i.e. the `AddrsFactory` output.
    pub(crate) external_addrs: Vec<Multiaddr>,
    /// The operator's `AddrsFactory`: transforms the dialable set before it is
    /// advertised.
    pub(crate) addrs_factory: Option<crate::builder::AddrsFactory>,
    /// The local address set as of the last tracker update, used to detect
    /// changes.
    pub(crate) local_addrs_last: Vec<Multiaddr>,
    /// The reachability tracker handle, shared with [`crate::Node`]. The
    /// builder installs it right after the actor starts, so the slot exists
    /// from the first event.
    pub(crate) tracker:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::autonat_v2::TrackerHandle>>>>,
}

impl State {
    /// The addresses for `peer` that have not expired. Expired entries are
    /// popped on read and also pruned on write.
    pub(crate) fn live_peer_addrs(&self, peer: &PeerId) -> Vec<Multiaddr> {
        let now = tokio::time::Instant::now();
        self.peerstore
            .get(peer)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|e| e.expires_at.is_none_or(|t| t > now))
                    .map(|e| e.addr.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A state for the table-driven tests in [`crate::tests`]: the maps the
    /// connmgr hooks touch, and nothing else. The local key is derived from a
    /// fixed peer ID so a test's near/far branch is reproducible.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            pending_queries: HashMap::new(),
            pending_dials: HashMap::new(),
            peer_dial_waiters: HashMap::new(),
            pending_self_refresh: HashMap::new(),
            peerstore: HashMap::new(),
            tagged: HashMap::new(),
            protected: HashMap::new(),
            connected_since: HashMap::new(),
            peer_conns: HashMap::new(),
            stream_counts: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            conns: HashMap::new(),
            pending_relay_limits: HashMap::new(),
            cpl_refreshed_at: HashMap::new(),
            cpl_refresh_pending: false,
            refresh_requested: false,
            refresh_requested_forced: false,
            refresh_waiters: Vec::new(),
            pass_waiters: Vec::new(),
            cpl_refresh_in_flight: None,
            cpl_refresh_self: None,
            cpl_pass_started: false,
            cpl_pass_snapshot: false,
            cpl_self_started: false,
            cpl_pass_timestamps: Vec::new(),
            cpl_refresh_deadline: None,
            cpl_refresh_cursor: 0,
            cpl_refresh_max: 0,
            refresh_cpl_limit: 0,
            cpl_refresh_extension: None,
            cpl_refresh_forced: false,
            local_key_hashed: crate::dht::refresh::sha256(&PeerId::random().to_bytes()),
            seeds: std::collections::HashSet::new(),
            seeding: Seeding::new(),
            rt_snapshot: None,
            dht_alpha: 1,
            fix_low_peers_pending: false,
            refresh_tick_queued: false,
            rt_freeze_at: None,
            rt_freeze_epoch: 0,
            dht_peers: std::collections::HashSet::new(),
            lookup_checks: dht::LookupCheckState::new(1),
            last_query_at: HashMap::new(),
            liveness_checks: HashMap::new(),
            dial_backoff: crate::backoff::DialBackoff::default(),
            dial_addrs: HashMap::new(),
            nat_enabled: None,
            nat: None,
            autonat_v2: None,
            autonat_servers: std::collections::HashSet::new(),
            confirmed: None,
            host_reachability: crate::autonat_v2::Reachability::Unknown,
            external_addrs: Vec::new(),
            addrs_factory: None,
            local_addrs_last: Vec::new(),
            tracker: std::sync::Arc::new(std::sync::Mutex::new(None)),
            autorelay: None,
            dht_auto: false,
        }
    }

    /// The CPL a peer's own ID falls into, i.e. the value the protected-bucket
    /// check compares against.
    #[cfg(test)]
    pub(crate) fn cpl_of(&self, peer: &PeerId) -> usize {
        let key = crate::dht::refresh::sha256(&peer.to_bytes());
        crate::dht::refresh::common_prefix_len(&self.local_key_hashed, &key)
    }
}
