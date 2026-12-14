//! AutoRelay: keep a small set of circuit-relay reservations so a node behind
//! NAT stays reachable.
//!
//! The finder is a state machine driven from the actor's tick; rust-libp2p has
//! no equivalent crate.
//!
//! Terminology:
//!
//! * **candidate** — a peer we have connected to that speaks circuit v2. Being
//!   a candidate does not imply the relay will grant a reservation.
//! * **relay** — a candidate we hold a reservation with.
//!
//! The finder stops while the node is publicly reachable and restarts on
//! `Private`/`Unknown`. AutoNAT reports those transitions through
//! `Event::StatusChanged`, and the actor maps them here.
//!
//! The reservation itself needs no upkeep loop: `libp2p-relay`'s client renews
//! it before the relay's `renewal_timeout`, so no periodic re-RESERVE is
//! needed.

use std::collections::HashMap;
use std::time::Duration;

use libp2p::{
    Multiaddr, PeerId, StreamProtocol, Swarm, core::transport::ListenerId, multiaddr::Protocol,
};
use tokio::time::Instant;

use crate::behaviour::Behaviour;

/// Upper bound on operator-supplied relay seeds, so repeated
/// `Node::add_relay_seed` calls cannot grow the map without bound.
const MAX_SEEDS: usize = 64;
const MAX_EXCLUDED: usize = 1024;

/// A configured relay seed needs a direct dial address; circuit addresses
/// depend on a relay that is not yet selected. The trailing `/p2p/<peer>` is
/// removed because the reservation listener appends its own.
pub(crate) fn usable_seed_addrs(addrs: &[Multiaddr]) -> Vec<Multiaddr> {
    addrs
        .iter()
        .filter(|a| !a.iter().any(|p| matches!(p, Protocol::P2pCircuit)))
        .map(crate::node::strip_p2p)
        .filter(|a| !a.is_empty())
        .collect()
}

/// Result of a relay reservation listener closing.
pub(crate) enum ClosedListener {
    /// The listener closed before the relay accepted the reservation.
    Failed(PeerId),
    /// An accepted reservation's listener closed; the relay was dropped.
    Removed(PeerId),
}

struct Seed {
    addrs: Vec<Multiaddr>,
    expires_at: Option<Instant>,
}

/// One peer that speaks circuit v2.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub added: Instant,
    pub addrs: Vec<Multiaddr>,
    pub expires_at: Option<Instant>,
}

impl Candidate {
    fn is_live(&self, now: Instant, max_age: Duration) -> bool {
        now.duration_since(self.added) < max_age
            && self.expires_at.is_none_or(|expiry| now < expiry)
    }

    fn expires_at_or_max_age(&self, max_age: Duration) -> Instant {
        match self.expires_at {
            Some(expiry) => expiry.min(self.added + max_age),
            None => self.added + max_age,
        }
    }
}

/// AutoRelay configuration. [`Config::default`] holds the default values.
///
/// The two candidate counts are clamped by the setters, not left as raw
/// fields: `set_max_candidates(n)` lowers `min_candidates` to `n` when it was
/// higher, and `set_min_candidates(n)` lowers `n` to `max_candidates` when it
/// was higher. The invariant is `min_candidates <= max_candidates`, and both
/// setters preserve it in either direction.
#[derive(Debug, Clone)]
pub struct Config {
    /// Reservations to hold at once.
    pub desired_relays: usize,
    /// How many candidates to gather before committing. Never above
    /// [`Config::max_candidates`].
    pub min_candidates: usize,
    /// Hard cap on the candidate set.
    pub max_candidates: usize,
    /// After this long, connect to whatever candidates we have.
    pub boot_delay: Duration,
    /// How long to avoid a candidate that refused us.
    pub backoff: Duration,
    /// Candidates older than this are dropped.
    pub max_candidate_age: Duration,
    /// Minimum spacing between relay searches.
    pub min_interval: Duration,
}

impl Config {
    /// Set the candidate-set cap, lowering `min_candidates` if needed.
    pub fn set_max_candidates(&mut self, n: usize) {
        self.max_candidates = n;
        if self.min_candidates > n {
            self.min_candidates = n;
        }
    }

    /// Set the minimum candidate count, capped at `max_candidates`.
    pub fn set_min_candidates(&mut self, n: usize) {
        self.min_candidates = n.min(self.max_candidates);
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            desired_relays: 2,
            min_candidates: 4,
            max_candidates: 20,
            boot_delay: Duration::from_secs(3 * 60),
            backoff: Duration::from_secs(60 * 60),
            max_candidate_age: Duration::from_secs(30 * 60),
            min_interval: Duration::from_secs(30),
        }
    }
}

/// The relay finder state.
pub(crate) struct AutoRelay {
    pub config: Config,
    /// Whether the finder is running. A public node has it stopped: no
    /// candidate searches, no candidate intake, no reservation attempts.
    running: bool,
    /// Candidates seen so far, keyed by peer.
    candidates: HashMap<PeerId, Candidate>,
    /// Operator-supplied seed peers and their addresses. They are offered
    /// before a DHT lookup, matching the configured-peer-first discovery
    /// order.
    seeds: HashMap<PeerId, Seed>,
    /// Peers explicitly excluded from automatic relay-candidate intake, such
    /// as DHT bootstrap nodes added through `Node::add_address`. `None` means
    /// permanent; `Some(expires_at)` mirrors a TTL address seed. An explicit
    /// `add_seed` clears the exclusion.
    excluded: HashMap<PeerId, Option<Instant>>,
    /// Whether a newly configured seed should bypass the search interval once.
    seed_dirty: bool,
    /// A candidate that failed to reserve is skipped until its entry expires.
    backoff: HashMap<PeerId, Instant>,
    /// Peers we hold a reservation with. The addresses are not kept here — the
    /// swarm reports the `/p2p-circuit` listen address and identify advertises
    /// it.
    relays: HashMap<PeerId, ()>,
    /// Written once at construction. A restart reuses it, so the boot delay
    /// only ever applies to the first relay this node ever gets.
    boot_time: Instant,
    /// Last relay search, for `min_interval`.
    last_search: Option<Instant>,
    /// Reservations still waiting for an answer, keyed by listener id. A
    /// failed reservation closes its listener, which is how the failure is
    /// observed.
    pending: HashMap<ListenerId, PeerId>,
    /// Active listeners of accepted reservations, so a closed listener can
    /// drop the relay it belongs to.
    accepted: HashMap<ListenerId, PeerId>,
    /// `/p2p-circuit` listen addresses a reservation produced. The swarm's
    /// listener set has them too, but a listener is removed when the
    /// reservation ends, so this is what `listen_addrs()` reports without a
    /// gap while a renewal replaces one.
    published: Vec<Multiaddr>,
    /// Backoff-pruning clock, set to the earliest expiry in the map.
    next_backoff: Instant,
    /// Candidate-pruning clock, set to the earliest expiry in the map.
    next_old_candidate_check: Instant,
}

impl AutoRelay {
    pub fn new(config: Config, now: Instant) -> Self {
        // Field assignment on a public struct skips the setters, so the
        // invariant `min_candidates <= max_candidates` is enforced here, the
        // one place the config is consumed.
        let config = Config {
            min_candidates: config.min_candidates.min(config.max_candidates),
            ..config
        };
        Self {
            next_backoff: now + config.backoff,
            next_old_candidate_check: now + config.max_candidate_age,
            config,
            // The initial reachability state is `Unknown`, and `Unknown`
            // starts the finder. Starting stopped would mean a node whose
            // reachability never changes never looks for a relay at all.
            running: true,
            candidates: HashMap::new(),
            seeds: HashMap::new(),
            excluded: HashMap::new(),
            seed_dirty: false,
            backoff: HashMap::new(),
            relays: HashMap::new(),
            boot_time: now,
            last_search: None,
            pending: HashMap::new(),
            accepted: HashMap::new(),
            published: Vec::new(),
        }
    }

    /// Driven from the actor's tick.
    ///
    /// Only start once enough candidates are known (or the boot delay
    /// expired), take them one at a time, and stop at `desired_relays`. The
    /// reservation itself is `Swarm::listen_on` with a `/p2p-circuit` address,
    /// which `libp2p-relay`'s client transport turns into a RESERVE request.
    pub fn step(&mut self, swarm: &mut Swarm<Behaviour>) {
        // The whole finder stops while Public, so a public node neither
        // searches nor reserves.
        if !self.running {
            return;
        }
        let now = Instant::now();
        self.prune(now);
        self.want_candidates(swarm, now);

        // Stop at `desired_relays` including the ones in flight; counting only
        // accepted reservations overshoots by the number started in the
        // meantime.
        if self.relays.len() + self.pending.len() >= self.config.desired_relays {
            return;
        }
        if !self.ready_to_reserve(now) {
            return;
        }

        // Select every candidate inside `max_candidate_age`, **shuffled**
        // before use, so the choice of relay varies run to run and across
        // peers instead of concentrating on whichever peer happens to sort
        // first.
        //
        // Walk that list and start a reservation with each until
        // `desired_relays` is reached. `Swarm::listen_on` returns as soon as
        // the listener is created, so the whole pass is synchronous and fits
        // in one step.
        let mut candidates: Vec<(PeerId, Vec<Multiaddr>)> = self
            .candidates
            .iter()
            .filter(|(p, c)| {
                c.is_live(now, self.config.max_candidate_age)
                    && !self.backoff.contains_key(*p)
                    && !self.relays.contains_key(*p)
                    && !self.is_pending(**p)
            })
            .map(|(p, c)| (*p, c.addrs.clone()))
            .collect();
        use rand::seq::SliceRandom;
        candidates.shuffle(&mut rand::rng());
        for (peer, addrs) in candidates {
            if self.relays.len() + self.pending.len() >= self.config.desired_relays {
                break;
            }
            // The relay client transport needs the relay's own address in
            // front of `/p2p-circuit`, so a candidate that only ever showed us
            // circuit addresses is unusable.
            let Some(direct) = addrs
                .iter()
                .find(|a| !a.iter().any(|p| matches!(p, Protocol::P2pCircuit)))
            else {
                self.candidates.remove(&peer);
                continue;
            };
            let mut listen_addr = crate::node::strip_p2p(direct);
            if listen_addr.is_empty() {
                self.candidates.remove(&peer);
                continue;
            }
            listen_addr.push(Protocol::P2p(peer));
            listen_addr.push(Protocol::P2pCircuit);

            match swarm.listen_on(listen_addr) {
                Ok(id) => {
                    // Remove the candidate as soon as its attempt starts:
                    // otherwise the next 50 ms tick sees it again (pending is
                    // counted in the desired-relay budget, but the candidate
                    // list is not) and starts duplicate RESERVE listeners.
                    self.pending.insert(id, peer);
                    self.candidates.remove(&peer);
                }
                Err(_) => self.reject_relay(peer, now),
            }
        }
    }

    /// The reservation attempt failed: the candidate is dropped and the peer
    /// goes on backoff.
    fn reject_relay(&mut self, peer: PeerId, now: Instant) {
        self.candidates.remove(&peer);
        self.backoff.insert(peer, now);
    }

    /// Keep topping up the candidate set while the node is short of relays.
    ///
    /// Configured seed peers are offered first; a DHT lookup for our own peer
    /// ID fills in additional candidates when no seed is available. The lookup
    /// is the one piece of this feature that costs real traffic, so candidate
    /// refills are gated on `min_interval` and on having fewer candidates than
    /// `min_candidates`.
    fn want_candidates(&mut self, swarm: &mut Swarm<Behaviour>, now: Instant) {
        if self.relays.len() + self.pending.len() >= self.config.desired_relays {
            return;
        }
        let due_by_interval = self
            .last_search
            .is_none_or(|t| now.duration_since(t) >= self.config.min_interval);
        if self.seed_dirty || due_by_interval {
            self.seed_dirty = false;
            if self.offer_seeds(now) {
                self.last_search = Some(now);
            }
            if !due_by_interval {
                return;
            }
        } else {
            return;
        }
        if self.candidates.len() >= self.config.min_candidates {
            return;
        }
        if crate::dht::table_view::routing_table_size(swarm) == 0 {
            return;
        }
        // The lookup reaches the same peers and identify fills in the protocol
        // list, so it is both the discovery and the connectivity step.
        let key = swarm.local_peer_id().to_bytes();
        let _ = swarm.behaviour_mut().kad.get_closest_peers_k(key);
        self.last_search = Some(now);
    }

    fn is_pending(&self, peer: PeerId) -> bool {
        self.pending.values().any(|p| *p == peer)
    }

    /// Offers configured seed peers as candidates. A seed already known as a
    /// relay, candidate, pending, or backed-off peer is skipped.
    fn offer_seeds(&mut self, now: Instant) -> bool {
        let pending: Vec<PeerId> = self.pending.values().copied().collect();
        let peers: Vec<PeerId> = {
            let mut peers: Vec<PeerId> = self.seeds.keys().copied().collect();
            peers.sort();
            peers
        };
        let mut added = false;
        for peer in peers {
            if self.candidates.len() >= self.config.max_candidates {
                break;
            }
            let Some(seed) = self.seeds.get(&peer) else {
                continue;
            };
            if seed.expires_at.is_some_and(|expiry| now >= expiry) {
                self.seeds.remove(&peer);
                continue;
            }
            if self.candidates.contains_key(&peer)
                || self.relays.contains_key(&peer)
                || self.backoff.contains_key(&peer)
                || pending.contains(&peer)
            {
                continue;
            }
            let addrs = usable_seed_addrs(&seed.addrs);
            if addrs.is_empty() {
                continue;
            }
            let candidate = Candidate {
                added: now,
                addrs,
                expires_at: seed.expires_at,
            };
            let check_at = candidate.expires_at_or_max_age(self.config.max_candidate_age);
            self.candidates.insert(peer, candidate);
            self.next_old_candidate_check = self.next_old_candidate_check.min(check_at);
            added = true;
        }
        added
    }

    /// Whether enough candidates exist to start reserving.
    ///
    /// The delay applies only while the finder holds **no** relays at all.
    /// Once one is held, any candidate is taken immediately — a restarted
    /// finder never waits again.
    fn ready_to_reserve(&self, now: Instant) -> bool {
        if self.relays.is_empty()
            && self.candidates.len() < self.config.min_candidates
            && now.duration_since(self.boot_time) < self.config.boot_delay
        {
            return false;
        }
        !self.candidates.is_empty()
    }

    /// Prune old candidates and expired backoff entries.
    ///
    /// Both clocks are re-armed to the *earliest* expiry still in the map, not
    /// `now + period`, so an entry never outlives its window by more than one
    /// tick.
    fn prune(&mut self, now: Instant) {
        self.seeds
            .retain(|_, seed| seed.expires_at.is_none_or(|expiry| now < expiry));
        self.excluded
            .retain(|_, expiry| expiry.is_none_or(|at| now < at));
        if now >= self.next_old_candidate_check {
            let age = self.config.max_candidate_age;
            self.candidates.retain(|_, c| c.is_live(now, age));
            self.next_old_candidate_check = self
                .candidates
                .values()
                .map(|c| c.expires_at_or_max_age(age))
                .min()
                .unwrap_or(now + age)
                .max(now);
        }
        if now >= self.next_backoff {
            let backoff = self.config.backoff;
            self.backoff.retain(|_, t| now.duration_since(*t) < backoff);
            self.next_backoff = self
                .backoff
                .values()
                .map(|t| *t + backoff)
                .min()
                .unwrap_or(now + backoff)
                .max(now);
        }
    }

    /// Records an operator-configured peer as a permanent seed source for
    /// relay candidates. The address list is copied; calling this again
    /// replaces the previous snapshot. Returns `false` when the seed table is
    /// full or no addresses were supplied.
    pub fn add_seed(&mut self, peer: PeerId, addrs: Vec<Multiaddr>) -> bool {
        self.insert_seed(peer, addrs, None)
    }

    /// Records a seed whose address snapshot expires after `ttl`.
    pub fn add_seed_with_ttl(
        &mut self,
        peer: PeerId,
        addrs: Vec<Multiaddr>,
        ttl: Duration,
    ) -> bool {
        self.insert_seed(peer, addrs, Some(Instant::now() + ttl))
    }

    pub fn can_add_seed(&self, peer: PeerId) -> bool {
        self.seeds.contains_key(&peer) || self.seeds.len() < MAX_SEEDS
    }

    pub fn is_seed(&self, peer: PeerId) -> bool {
        self.seeds.contains_key(&peer)
    }

    fn insert_seed(
        &mut self,
        peer: PeerId,
        addrs: Vec<Multiaddr>,
        expires_at: Option<Instant>,
    ) -> bool {
        let addrs = usable_seed_addrs(&addrs);
        if addrs.is_empty() {
            return false;
        }
        if !self.seeds.contains_key(&peer) && self.seeds.len() >= MAX_SEEDS {
            return false;
        }
        self.seeds.insert(peer, Seed { addrs, expires_at });
        self.candidates.remove(&peer);
        self.excluded.remove(&peer);
        self.seed_dirty = true;
        true
    }

    /// Excludes a peer from automatic relay-candidate intake. Used for DHT
    /// bootstrap peers, which are not relay candidates unless explicitly
    /// seeded later. `ttl` mirrors a time-limited address seed.
    pub fn exclude_peer(&mut self, peer: PeerId, ttl: Option<Duration>) {
        self.candidates.remove(&peer);
        self.seeds.remove(&peer);
        if !self.excluded.contains_key(&peer) {
            let now = Instant::now();
            self.excluded
                .retain(|_, expiry| expiry.is_none_or(|at| now < at));
            if self.excluded.len() >= MAX_EXCLUDED {
                return;
            }
        }
        self.excluded
            .insert(peer, ttl.map(|ttl| Instant::now() + ttl));
    }

    fn is_excluded(&mut self, peer: PeerId, now: Instant) -> bool {
        let Some(expiry) = self.excluded.get(&peer).copied() else {
            return false;
        };
        if expiry.is_none_or(|at| now < at) {
            return true;
        }
        self.excluded.remove(&peer);
        false
    }

    /// Drops a seed and any candidate that came from it.
    pub fn remove_seed(&mut self, peer: PeerId) {
        self.seeds.remove(&peer);
        self.candidates.remove(&peer);
    }

    /// A peer that speaks circuit v2 is a candidate. identify has already
    /// delivered the protocol list by the time this runs, so no extra
    /// connection or wait is needed.
    ///
    /// `relayed` is the public-node check: a peer we only reached over a
    /// circuit is not a usable relay.
    pub fn on_peer_identified(
        &mut self,
        peer: PeerId,
        addrs: Vec<Multiaddr>,
        speaks_v2: bool,
        relayed: bool,
    ) {
        if !self.running
            || !speaks_v2
            || relayed
            || self.is_excluded(peer, Instant::now())
            || self.relays.contains_key(&peer)
            || self.candidates.contains_key(&peer)
            || self.backoff.contains_key(&peer)
            || self.is_pending(peer)
        {
            return;
        }
        // The candidate map is capped so a long-running node cannot accumulate
        // every HOP-speaking peer it ever meets.
        if self.candidates.len() >= self.config.max_candidates {
            return;
        }
        let now = Instant::now();
        self.candidates.insert(
            peer,
            Candidate {
                added: now,
                addrs,
                expires_at: None,
            },
        );
        self.next_old_candidate_check = self
            .next_old_candidate_check
            .min(now + self.config.max_candidate_age);
    }

    /// A reservation was accepted: `NewListenAddr` carried a `/p2p-circuit`
    /// address on the listener `step` started.
    ///
    /// Returns the relay peer so the actor can protect it from trimming.
    pub fn on_reserved(&mut self, listener: ListenerId, addr: Multiaddr) -> Option<PeerId> {
        let peer = self
            .pending
            .get(&listener)
            .copied()
            .or_else(|| self.accepted.get(&listener).copied())?;
        if !self.published.contains(&addr) {
            self.published.push(addr);
        }
        self.pending.remove(&listener);
        self.candidates.remove(&peer);
        self.backoff.remove(&peer);
        self.relays.insert(peer, ());
        self.accepted.insert(listener, peer);
        Some(peer)
    }

    /// A reservation listener closed.
    ///
    /// `libp2p-relay` closes the listener both when a RESERVE is refused and
    /// when the dial to the relay fails — it does not separate the two in an
    /// enum, but the close reason does: a refused reservation closes the
    /// transport listener with an error, while a terminal dial failure drops
    /// the pending command and closes the listener channel with `Ok(())`.
    /// Only the refused case goes on backoff; an unreachable peer is retried
    /// by the seed/lookup pacing in `want_candidates` instead of on every
    /// tick.
    ///
    /// A listener that had already produced a `/p2p-circuit` address is an
    /// accepted reservation that ended (for example its renewal failed while
    /// the relay connection stayed up). Its relay and advertised addresses
    /// must be removed here, not only when the underlying connection drops.
    pub fn on_listener_closed(
        &mut self,
        listener: ListenerId,
        refused: bool,
    ) -> Option<ClosedListener> {
        if let Some(peer) = self.pending.remove(&listener) {
            self.candidates.remove(&peer);
            if refused {
                self.backoff.insert(peer, Instant::now());
            }
            return Some(ClosedListener::Failed(peer));
        }
        if let Some(peer) = self.accepted.remove(&listener) {
            if self.accepted.values().any(|other| *other == peer) {
                return None;
            }
            self.relays.remove(&peer);
            self.published.retain(|a| !contains_peer(a, peer));
            return Some(ClosedListener::Removed(peer));
        }
        None
    }

    /// Losing a relay drops its reservation and its advertised address.
    ///
    /// Returns the relay peer when one was actually dropped, so the actor can
    /// release its connmgr protection.
    pub fn on_relay_disconnected(&mut self, peer: PeerId) -> bool {
        if self.relays.remove(&peer).is_none() {
            return false;
        }
        self.published.retain(|a| !contains_peer(a, peer));
        self.accepted.retain(|_, p| *p != peer);
        true
    }

    /// Handle the two reachability transitions the actor sees.
    pub fn set_public(&mut self, public: bool) {
        if public {
            // The finder stops entirely: no searches, no new candidates, no
            // reservations. The ones already held stay and keep being
            // advertised; they are only unadvertised when the relay goes away.
            //
            // Stopping only stops the finder; `candidates`, `backoff` and
            // `relays` all survive, so a later restart reuses them and a
            // candidate search can be skipped while `min_candidates` are
            // already held. Clearing them here would re-query and re-dial
            // peers that are still usable, and would forget a 1 h backoff.
            self.running = false;
        } else {
            // Restarting is idempotent; the boot timer is **not** re-armed —
            // `boot_time` is written once at construction.
            self.running = true;
        }
    }

    /// The `/p2p-circuit` addresses a reservation produced.
    pub fn published(&self) -> &[Multiaddr] {
        &self.published
    }
}

/// The connmgr protection tag held on every peer we have a reservation with.
pub(crate) const AUTORELAY_TAG: &str = "autorelay";

/// Whether an address advertises the given peer, i.e. ends in
/// `/p2p/<peer>` or `/p2p/<peer>/p2p-circuit`.
fn contains_peer(addr: &Multiaddr, peer: PeerId) -> bool {
    addr.iter()
        .any(|p| matches!(p, Protocol::P2p(id) if id == peer))
}

/// Whether the peer speaks the circuit-relay v2 HOP protocol, the gate applied
/// before treating a peer as a candidate.
pub(crate) fn speaks_relay_v2(protocols: &[StreamProtocol]) -> bool {
    protocols
        .iter()
        .any(|p| p.as_ref() == libp2p::relay::HOP_PROTOCOL_NAME)
}

#[cfg(test)]
mod tests;
