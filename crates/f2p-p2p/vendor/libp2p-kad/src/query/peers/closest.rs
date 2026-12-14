// Copyright 2019 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use std::{
    collections::btree_map::{BTreeMap, Entry},
    num::NonZeroUsize,
    time::Duration,
};

use web_time::Instant;

use super::*;
use crate::{
    ALPHA_VALUE, K_VALUE,
    kbucket::{Distance, Key, KeyBytes},
};

pub(crate) mod disjoint;
/// A peer iterator for a dynamically changing list of peers, sorted by increasing
/// distance to a chosen target.
#[derive(Debug, Clone)]
pub struct ClosestPeersIter {
    config: ClosestPeersIterConfig,

    /// The target whose distance to any peer determines the position of
    /// the peer in the iterator.
    target: KeyBytes,

    /// The internal iterator state.
    state: State,

    /// The closest peers to the target, ordered by increasing distance.
    closest_peers: BTreeMap<Distance, Peer>,

    /// The number of peers for which the iterator is currently waiting for results.
    num_waiting: usize,
}

/// Configuration for a `ClosestPeersIter`.
#[derive(Debug, Clone)]
pub struct ClosestPeersIterConfig {
    /// Allowed level of parallelism.
    ///
    /// The `α` parameter in the Kademlia paper. The maximum number of peers that
    /// the iterator is allowed to wait for in parallel while iterating towards the closest
    /// nodes to a target. Defaults to `ALPHA_VALUE`.
    pub parallelism: NonZeroUsize,

    /// Number of results (closest peers) to search for.
    ///
    /// The number of closest peers for which the iterator must obtain successful results
    /// in order to finish successfully. Defaults to `K_VALUE`.
    pub num_results: NonZeroUsize,

    /// The `β` parameter in the Kademlia paper: how many of the closest peers
    /// must have answered before the lookup may stop.
    ///
    /// go-libp2p sets this to `DefaultResiliency = 3` on the Amino DHT and
    /// terminates as soon as the β closest live peers have all responded
    /// (`query.go:isLookupTermination`). rust's stock iterator instead waits
    /// for `num_results` (k = 20) *successful* responses, which on a public DHT
    /// costs many extra dial rounds per lookup.
    pub beta: NonZeroUsize,

    /// The timeout for a single peer.
    ///
    /// If a successful result is not reported for a peer within this timeout
    /// window, the iterator considers the peer unresponsive and will not wait for
    /// the peer when evaluating the termination conditions, until and unless a
    /// result is delivered. Defaults to `10` seconds.
    pub peer_timeout: Duration,
}

impl Default for ClosestPeersIterConfig {
    fn default() -> Self {
        ClosestPeersIterConfig {
            parallelism: ALPHA_VALUE,
            num_results: K_VALUE,
            beta: NonZeroUsize::new(3).expect("3 > 0"),
            peer_timeout: Duration::from_secs(10),
        }
    }
}

impl ClosestPeersIter {
    /// Creates a new iterator with a default configuration.
    pub fn new<I>(target: KeyBytes, known_closest_peers: I) -> Self
    where
        I: IntoIterator<Item = Key<PeerId>>,
    {
        Self::with_config(
            ClosestPeersIterConfig::default(),
            target,
            known_closest_peers,
        )
    }

    /// Creates a new iterator with the given configuration.
    pub fn with_config<I, T>(
        config: ClosestPeersIterConfig,
        target: T,
        known_closest_peers: I,
    ) -> Self
    where
        I: IntoIterator<Item = Key<PeerId>>,
        T: Into<KeyBytes>,
    {
        let target = target.into();

        // Initialise the closest peers to start the iterator with.
        let closest_peers = BTreeMap::from_iter(
            known_closest_peers
                .into_iter()
                .map(|key| {
                    let distance = key.distance(&target);
                    let state = PeerState::NotContacted;
                    (distance, Peer { key, state })
                })
                .take(K_VALUE.into()),
        );

        // The iterator initially makes progress by iterating towards the target.
        let state = State::Iterating { no_progress: 0 };

        ClosestPeersIter {
            config,
            target,
            state,
            closest_peers,
            num_waiting: 0,
        }
    }

    /// Callback for delivering the result of a successful request to a peer.
    ///
    /// Delivering results of requests back to the iterator allows the iterator to make
    /// progress. The iterator is said to make progress either when the given
    /// `closer_peers` contain a peer closer to the target than any peer seen so far,
    /// or when the iterator did not yet accumulate `num_results` closest peers and
    /// `closer_peers` contains a new peer, regardless of its distance to the target.
    ///
    /// If the iterator is currently waiting for a result from `peer`,
    /// the iterator state is updated and `true` is returned. In that
    /// case, after calling this function, `next` should eventually be
    /// called again to obtain the new state of the iterator.
    ///
    /// If the iterator is finished, it is not currently waiting for a
    /// result from `peer`, or a result for `peer` has already been reported,
    /// calling this function has no effect and `false` is returned.
    pub fn on_success<I>(&mut self, peer: &PeerId, closer_peers: I) -> bool
    where
        I: IntoIterator<Item = PeerId>,
    {
        if let State::Finished = self.state {
            return false;
        }

        let key = Key::from(*peer);
        let distance = key.distance(&self.target);

        // go's `updateState` (`query.go:519-524`) adds every heard peer
        // *before* it looks at the responder's own state, and the two are
        // independent: a response that arrives for a peer whose request was
        // already settled (a concurrent dial to the same peer, a stream the
        // other side closed) still contributes its closer peers. Returning
        // early there drops the whole response — and when that response was
        // the one carrying the target, the lookup never hears of it.
        //
        // The return value is only "this call transitioned the responder to
        // Succeeded", which is what go's `stats.success` counts.
        let transitioned = if let Entry::Occupied(mut e) = self.closest_peers.entry(distance)
            && matches!(e.get().state, PeerState::Waiting)
        {
            debug_assert!(self.num_waiting > 0);
            self.num_waiting -= 1;
            e.get_mut().state = PeerState::Succeeded;
            true
        } else {
            false
        };

        let mut cur_range = distance;
        let num_results = self.config.num_results.get();
        // furthest_peer is the furthest peer in range among the closest_peers
        let furthest_peer = self
            .closest_peers
            .iter()
            .enumerate()
            .nth(num_results - 1)
            .map(|(_, peer)| peer)
            .or_else(|| self.closest_peers.iter().last());
        if let Some((dist, _)) = furthest_peer {
            cur_range = *dist;
        }

        // Incorporate the reported closer peers into the iterator.
        //
        // The iterator makes progress if:
        //     1, the iterator did not yet accumulate enough closest peers.
        //   OR
        //     2, any of the new peers is closer to the target than any peer seen so far
        //        (i.e. is the first entry after being incorporated)
        let mut progress = self.closest_peers.len() < self.config.num_results.get();
        for peer in closer_peers {
            let key = peer.into();
            let distance = self.target.distance(&key);
            let peer = Peer {
                key,
                state: PeerState::NotContacted,
            };

            let is_first_insert = match self.closest_peers.entry(distance) {
                Entry::Occupied(_) => false,
                Entry::Vacant(entry) => {
                    entry.insert(peer);
                    true
                }
            };

            progress = (is_first_insert && distance < cur_range) || progress;
        }

        // Update the iterator state.
        self.state = match self.state {
            State::Iterating { no_progress } => {
                let no_progress = if progress { 0 } else { no_progress + 1 };
                if no_progress >= self.config.parallelism.get() {
                    State::Stalled
                } else {
                    State::Iterating { no_progress }
                }
            }
            State::Stalled => {
                if progress {
                    State::Iterating { no_progress: 0 }
                } else {
                    State::Stalled
                }
            }
            State::Finished => State::Finished,
        };

        transitioned
    }

    /// Callback for informing the iterator about a failed request to a peer.
    ///
    /// If the iterator is currently waiting for a result from `peer`,
    /// the iterator state is updated and `true` is returned. In that
    /// case, after calling this function, `next` should eventually be
    /// called again to obtain the new state of the iterator.
    ///
    /// If the iterator is finished, it is not currently waiting for a
    /// result from `peer`, or a result for `peer` has already been reported,
    /// calling this function has no effect and `false` is returned.
    pub fn on_failure(&mut self, peer: &PeerId) -> bool {
        if let State::Finished = self.state {
            return false;
        }

        let key = Key::from(*peer);
        let distance = key.distance(&self.target);

        match self.closest_peers.entry(distance) {
            Entry::Vacant(_) => return false,
            Entry::Occupied(mut e) => match e.get().state {
                PeerState::Waiting => {
                    debug_assert!(self.num_waiting > 0);
                    self.num_waiting -= 1;
                    e.get_mut().state = PeerState::Failed
                }
                PeerState::NotContacted | PeerState::Failed | PeerState::Succeeded => return false,
            },
        }

        true
    }

    /// Returns the list of peers for which the iterator is currently waiting
    /// for results.
    pub fn waiting(&self) -> impl Iterator<Item = &PeerId> {
        self.closest_peers
            .values()
            .filter_map(|peer| match peer.state {
                PeerState::Waiting => Some(peer.key.preimage()),
                _ => None,
            })
    }

    /// Returns the number of peers for which the iterator is currently
    /// waiting for results.
    pub fn num_waiting(&self) -> usize {
        self.num_waiting
    }

    /// Returns true if the iterator is waiting for a response from the given peer.
    pub fn is_waiting(&self, peer: &PeerId) -> bool {
        self.waiting().any(|p| peer == p)
    }

    /// Returns the peers that answered the query successfully — go's
    /// `PeerQueried` state.
    ///
    /// go's follow-up phase dials only `PeerHeard`/`PeerWaiting`
    /// (`query.go:115-120`); this is what lets the caller skip the peers that
    /// are already known to be reachable.
    pub fn succeeded(&self) -> impl Iterator<Item = &PeerId> {
        self.closest_peers
            .values()
            .filter_map(|peer| match peer.state {
                PeerState::Succeeded => Some(peer.key.preimage()),
                _ => None,
            })
    }

    /// Advances the state of the iterator, potentially getting a new peer to contact.
    pub fn next(&mut self, _now: Instant) -> PeersIterState<'_> {
        if let State::Finished = self.state {
            return PeersIterState::Finished;
        }

        // No per-peer deadline is applied here.
        //
        // go has exactly one: `dhtReadMessageTimeout = 10 * time.Second`
        // (`internal/net/message_manager.go:28`), enforced by the request
        // itself. `queryPeer` returns an error when it fires and the peer
        // becomes `PeerUnreachable` only then (`query.go:428-450`). The
        // handler enforces the same deadline on the same request
        // (`DEFAULT_SUBSTREAMS_TIMEOUT_S = 10s`, `protocol.rs:63`) and reports
        // `HandlerEvent::QueryError` (`handler.rs:755-762`), which reaches
        // `on_failure`.
        //
        // Only release a peer's slot when the request completes or fails.
        // A separate lookup timer could remove an in-flight peer from the
        // β window and end the lookup early, or allow more than α requests
        // to run concurrently.

        // go's `isLookupTermination` (`query.go:381-389`): the lookup may stop
        // once the β closest *live* peers have all answered. A closer peer that
        // is still heard-but-unqueried or in flight blocks termination, which
        // is what makes go's result set the true k closest rather than the
        // first β that happened to reply.
        if self.go_lookup_termination() {
            self.state = State::Finished;
            return PeersIterState::Finished;
        }

        let at_capacity = self.at_capacity();

        for peer in self.closest_peers.values_mut() {
            if let PeerState::NotContacted = peer.state {
                if at_capacity {
                    return PeersIterState::WaitingAtCapacity;
                }
                peer.state = PeerState::Waiting;
                self.num_waiting += 1;
                return PeersIterState::Waiting(Some(Cow::Borrowed(peer.key.preimage())));
            }
        }

        if self.num_waiting > 0 {
            // Still waiting for results, but there are no new peers to contact
            // right now. Report `WaitingAtCapacity` when the α slots are all
            // taken: `ClosestDisjointPeersIter` uses that to tell a path that
            // is merely full from one that has run out of candidates, and the
            // query pool uses it to hold off on new queries. Stock
            // `ClosestPeersIter::next` made the same distinction (it returned
            // `WaitingAtCapacity` from inside the `Waiting` arm).
            if at_capacity {
                PeersIterState::WaitingAtCapacity
            } else {
                PeersIterState::Waiting(None)
            }
        } else {
            // All available peers have been contacted and none is outstanding:
            // go's `isStarvationTermination` (`query.go:391-393`).
            self.state = State::Finished;
            PeersIterState::Finished
        }
    }

    /// go's `isLookupTermination` (`query.go:381-389`).
    ///
    /// `GetClosestNInStates(beta, PeerHeard, PeerWaiting, PeerQueried)` returns
    /// the β closest peers that are not `PeerUnreachable`; the lookup is done
    /// only when every one of them is `PeerQueried`. When fewer than β live
    /// peers are known, all of them must have answered.
    fn go_lookup_termination(&self) -> bool {
        let beta = self.config.beta.get();
        let mut live = 0usize;
        for peer in self.closest_peers.values() {
            // go: `PeerUnreachable` — excluded from `GetClosestNInStates`.
            if matches!(peer.state, PeerState::Failed) {
                continue;
            }
            // A closer live peer that has not answered blocks termination.
            if !matches!(peer.state, PeerState::Succeeded) {
                return false;
            }
            live += 1;
            if live >= beta {
                return true;
            }
        }
        // All live peers answered, but there are fewer than β of them.
        live > 0
    }

    /// Immediately transitions the iterator to [`PeersIterState::Finished`].
    pub fn finish(&mut self) {
        self.state = State::Finished
    }

    /// Checks whether the iterator has finished.
    pub fn is_finished(&self) -> bool {
        self.state == State::Finished
    }

    /// Consumes the iterator, returning the closest peers.
    ///
    /// Patched for go-libp2p parity. go's `lookupWithFollowupResult.peers` is
    /// `GetClosestNInStates(k, PeerHeard, PeerWaiting, PeerQueried)`: every peer
    /// the lookup *heard about* in a live state, whether or not it answered.
    /// rust's stock version keeps only `Succeeded`, so a peer that was heard and
    /// dialled but rejected the DHT protocol is dropped entirely — which is
    /// exactly the peer `FindPeer` is looking for when the target sits behind
    /// NAT and cannot speak the DHT protocol from that address.
    ///
    /// go has no *separate* per-peer deadline beyond the RPC read timeout:
    /// `dhtReadMessageTimeout = 10 * time.Second`
    /// (`internal/net/message_manager.go:28`). The handler enforces that same
    /// deadline on the request and reports `QueryError`, which becomes
    /// `Failed` here — go's `PeerUnreachable` (`query.go:428-450`), excluded
    /// from this list.
    ///
    /// `Failed` is go's `PeerUnreachable` (dial error or RPC error).
    pub fn into_result(self) -> impl Iterator<Item = PeerId> {
        self.into_result_with_states().map(|(peer, _)| peer)
    }

    /// `into_result` with each peer's final state, for callers that must tell
    /// go's `PeerQueried`/`PeerWaiting` from `PeerHeard` the way `FindPeer`
    /// does (`routing.go:697-706`): only the first two count as "dialled during
    /// the query". `PeerHeard` alone is not a find.
    pub fn into_result_with_states(self) -> impl Iterator<Item = (PeerId, PeerStateOut)> {
        self.closest_peers
            .into_values()
            .filter_map(|peer| {
                let state = match peer.state {
                    // go: PeerQueried / PeerWaiting / PeerHeard.
                    PeerState::Succeeded => PeerStateOut::Succeeded,
                    PeerState::Waiting => PeerStateOut::Waiting,
                    PeerState::NotContacted => PeerStateOut::Heard,
                    // go: PeerUnreachable.
                    PeerState::Failed => return None,
                };
                Some((peer.key.into_preimage(), state))
            })
            .take(self.config.num_results.get())
    }

    /// Checks if the iterator is at capacity w.r.t. the permitted parallelism.
    ///
    /// hit go's `alpha` bound in every state. rust's stock version allows
    /// `max(num_results, parallelism)` — twenty concurrent requests with the
    /// default K — while stalled, which is twice the parallelism and twice the
    /// connections go ever has in flight:
    ///
    /// ```go
    /// maxNumQueriesToSpawn := alpha - q.queryPeers.NumWaiting()
    /// ```
    ///
    /// `query.go:311`. go never exceeds `alpha` at any point of the lookup, so
    /// neither does this.
    fn at_capacity(&self) -> bool {
        match self.state {
            State::Stalled | State::Iterating { .. } => {
                self.num_waiting >= self.config.parallelism.get()
            }
            State::Finished => true,
        }
    }
}

////////////////////////////////////////////////////////////////////////////////
// Private state

/// Internal state of the iterator.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum State {
    /// The iterator is making progress by iterating towards `num_results` closest
    /// peers to the target with a maximum of `parallelism` peers for which the
    /// iterator is waiting for results at a time.
    ///
    /// > **Note**: When the iterator switches back to `Iterating` after being
    /// > `Stalled`, it may temporarily be waiting for more than `parallelism`
    /// > results from peers, with new peers only being considered once
    /// > the number pending results drops below `parallelism`.
    Iterating {
        /// The number of consecutive results that did not yield a peer closer
        /// to the target. When this number reaches `parallelism` and no new
        /// peer was discovered or at least `num_results` peers are known to
        /// the iterator, it is considered `Stalled`.
        no_progress: usize,
    },

    /// A iterator is stalled when it did not make progress after `parallelism`
    /// consecutive successful results (see `on_success`).
    ///
    /// While the iterator is stalled, the maximum allowed parallelism for pending
    /// results is increased to `num_results` in an attempt to finish the iterator.
    /// If the iterator can make progress again upon receiving the remaining
    /// results, it switches back to `Iterating`. Otherwise it will be finished.
    Stalled,

    /// The iterator is finished.
    ///
    /// A iterator finishes either when it has collected `num_results` results
    /// from the closest peers (not counting those that failed or are unresponsive)
    /// or because the iterator ran out of peers that have not yet delivered
    /// results (or failed).
    Finished,
}

/// A peer's final lookup state, as a caller observes it.
///
/// Mirrors go's `qpeerset.PeerState` for the states that reach a result set:
/// `PeerQueried` → `Succeeded`, `PeerWaiting` → `Waiting`, `PeerHeard` →
/// `Heard`. `PeerUnreachable` never appears — `constructLookupResult` filters
/// it out (`query.go:256`).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum PeerStateOut {
    Heard,
    Waiting,
    Succeeded,
}

/// Representation of a peer in the context of a iterator.
#[derive(Debug, Clone)]
struct Peer {
    key: Key<PeerId>,
    state: PeerState,
}

/// The state of a single `Peer`.
///
/// These are exactly go's four (`qpeerset/peerset.go:14-23`):
///
/// | go | here |
/// |---|---|
/// | `PeerHeard` | `NotContacted` |
/// | `PeerWaiting` | `Waiting` |
/// | `PeerQueried` | `Succeeded` |
/// | `PeerUnreachable` | `Failed` |
#[derive(Debug, Copy, Clone)]
enum PeerState {
    /// go's `PeerHeard`: heard about, not yet contacted.
    ///
    /// This is the starting state for every peer.
    NotContacted,

    /// go's `PeerWaiting`: a request is outstanding.
    Waiting,

    /// go's `PeerUnreachable`: dial error, RPC error, or read timeout.
    ///
    /// Reached only from `on_failure`, which is what the handler's
    /// `QueryError` produces — go's `queryPeer` error branch
    /// (`query.go:428-450`).
    Failed,

    /// A successful result from the peer has been delivered.
    ///
    /// This is a final state, reached as a result of a call to `on_success`.
    Succeeded,
}

#[cfg(test)]
mod tests {

    use libp2p_core::multihash::Multihash;
    use quickcheck::*;
    use crate::test_util::GenRange;
    use rand::{RngExt, SeedableRng, rngs::StdRng};

    use super::*;
    use crate::SHA_256_MH;

    fn random_peers<R: RngExt>(n: usize, g: &mut R) -> Vec<PeerId> {
        (0..n)
            .map(|_| {
                PeerId::from_multihash(
                    Multihash::wrap(SHA_256_MH, &g.random::<[u8; 32]>()).unwrap(),
                )
                .unwrap()
            })
            .collect()
    }

    fn sorted<T: AsRef<KeyBytes>>(target: &T, peers: &[Key<PeerId>]) -> bool {
        peers
            .windows(2)
            .all(|w| w[0].distance(&target) < w[1].distance(&target))
    }

    #[derive(Clone, Debug)]
    struct ArbitraryPeerId(PeerId);

    impl Arbitrary for ArbitraryPeerId {
        fn arbitrary(g: &mut Gen) -> ArbitraryPeerId {
            let hash: [u8; 32] = core::array::from_fn(|_| u8::arbitrary(g));
            let peer_id =
                PeerId::from_multihash(Multihash::wrap(SHA_256_MH, &hash).unwrap()).unwrap();
            ArbitraryPeerId(peer_id)
        }
    }

    impl Arbitrary for ClosestPeersIter {
        fn arbitrary(g: &mut Gen) -> ClosestPeersIter {
            let known_closest_peers = (0..g.random_range(1..60u8))
                .map(|_| Key::from(ArbitraryPeerId::arbitrary(g).0))
                .collect::<Vec<_>>();
            let target = Key::from(ArbitraryPeerId::arbitrary(g).0);
            let config = ClosestPeersIterConfig {
                parallelism: NonZeroUsize::new(g.random_range(1..10)).unwrap(),
                num_results: NonZeroUsize::new(g.random_range(1..25)).unwrap(),
                beta: NonZeroUsize::new(g.random_range(1..5)).unwrap(),
                peer_timeout: Duration::from_secs(g.random_range(10..30)),
            };
            ClosestPeersIter::with_config(config, target, known_closest_peers)
        }
    }

    #[derive(Clone, Debug)]
    struct Seed([u8; 32]);

    impl Arbitrary for Seed {
        fn arbitrary(g: &mut Gen) -> Seed {
            let seed = core::array::from_fn(|_| u8::arbitrary(g));
            Seed(seed)
        }
    }

    #[test]
    fn new_iter() {
        fn prop(iter: ClosestPeersIter) {
            let target = iter.target;

            let (keys, states): (Vec<_>, Vec<_>) = iter
                .closest_peers
                .values()
                .map(|e| (e.key, &e.state))
                .unzip();

            let none_contacted = states.iter().all(|s| matches!(s, PeerState::NotContacted));

            assert!(none_contacted, "Unexpected peer state in new iterator.");
            assert!(
                sorted(&target, &keys),
                "Closest peers in new iterator not sorted by distance to target."
            );
            assert_eq!(
                iter.num_waiting(),
                0,
                "Unexpected peers in progress in new iterator."
            );
            // `into_result` keeps `NotContacted` peers: go's result set is
            // `GetClosestNInStates(k, PeerHeard, PeerWaiting, PeerQueried)`
            // (`query.go:256`), and `NotContacted` is `PeerHeard`. It is capped
            // at the iterator's own `num_results`, not at the global K.
            let cap = iter.config.num_results.get();
            assert_eq!(
                iter.into_result().count(),
                keys.len().min(cap),
                "Unexpected closest peers in new iterator"
            );
        }

        QuickCheck::new().tests(10).quickcheck(prop as fn(_) -> _)
    }

    #[test]
    fn termination_and_parallelism() {
        fn prop(mut iter: ClosestPeersIter, seed: Seed) {
            let now = Instant::now();
            let mut rng = StdRng::from_seed(seed.0);

            let mut expected = iter
                .closest_peers
                .values()
                .map(|e| e.key)
                .collect::<Vec<_>>();
            let num_known = expected.len();
            let max_parallelism = usize::min(iter.config.parallelism.get(), num_known);

            let target = iter.target;
            let mut remaining;
            let mut num_failures = 0;

            'finished: loop {
                if expected.is_empty() {
                    break;
                }
                // Split off the next up to `parallelism` expected peers.
                else if expected.len() < max_parallelism {
                    remaining = Vec::new();
                } else {
                    remaining = expected.split_off(max_parallelism);
                }

                // Advance for maximum parallelism.
                for k in expected.iter() {
                    match iter.next(now) {
                        PeersIterState::Finished => break 'finished,
                        PeersIterState::Waiting(Some(p)) => assert_eq!(&*p, k.preimage()),
                        PeersIterState::Waiting(None) => panic!("Expected another peer."),
                        PeersIterState::WaitingAtCapacity => {
                            panic!("Unexpectedly reached capacity.")
                        }
                    }
                }
                let num_waiting = iter.num_waiting();
                assert_eq!(num_waiting, expected.len());

                // Check the bounded parallelism. go has no separate
                // `WaitingAtCapacity` outcome: its `run` loop computes
                // `alpha - NumWaiting()` and spawns whatever that allows
                // (`query.go:311`), so "at capacity with nothing new to send"
                // is just "wait". Both variants mean the same thing to the
                // caller, and the query layer treats them identically.
                if iter.at_capacity() {
                    assert!(matches!(
                        iter.next(now),
                        PeersIterState::WaitingAtCapacity | PeersIterState::Waiting(None)
                    ))
                }

                // Report results back to the iterator with a random number of "closer"
                // peers or an error, thus finishing the "in-flight requests".
                for (i, k) in expected.iter().enumerate() {
                    if rng.random_bool(0.75) {
                        let num_closer = rng.random_range(0..iter.config.num_results.get() + 1);
                        let closer_peers = random_peers(num_closer, &mut rng);
                        remaining.extend(closer_peers.iter().cloned().map(Key::from));
                        iter.on_success(k.preimage(), closer_peers);
                    } else {
                        num_failures += 1;
                        iter.on_failure(k.preimage());
                    }
                    assert_eq!(iter.num_waiting(), num_waiting - (i + 1));
                }

                // Re-sort the remaining expected peers for the next "round".
                remaining.sort_by_key(|k| target.distance(&k));

                expected = remaining
            }

            // The iterator must be finished.
            assert_eq!(iter.next(now), PeersIterState::Finished);
            assert_eq!(iter.state, State::Finished);

            // go terminates a lookup by starvation or by `isLookupTermination`
            // (`query.go:361-377`). Under β termination (`query.go:381-389`)
            // only the β closest *live* peers must have answered; a farther
            // peer can legitimately remain heard-but-unqueried, so the stock
            // "every known peer was contacted" assertion does not hold. Under
            // starvation (`query.go:391-393`) every live peer is `Succeeded`
            // anyway, so this covers both terminations.
            let beta = iter.config.beta.get();
            let beta_closest_contacted = iter
                .closest_peers
                .values()
                .filter(|e| !matches!(e.state, PeerState::Failed))
                .take(beta)
                .all(|e| matches!(e.state, PeerState::Succeeded));

            let target = iter.target;
            let num_results = iter.config.num_results;
            let result = iter.into_result();
            let closest = result.map(Key::from).collect::<Vec<_>>();

            assert!(sorted(&target, &closest));

            if closest.len() < num_results.get() {
                // The iterator returned fewer results than requested. Therefore
                // either the initial number of known peers must have been
                // less than the desired number of results, or there must
                // have been failures.
                assert!(num_known < num_results.get() || num_failures > 0);
                // Whatever ended the lookup, it stopped on go's terms: the β
                // closest live peers had all answered (lookup termination) or
                // there was nothing left to query (starvation). Stock asserted
                // "every known peer was contacted", which β termination
                // deliberately does not require.
                assert!(
                    beta_closest_contacted,
                    "The β closest live peers have not all been contacted."
                );
            } else {
                assert_eq!(num_results.get(), closest.len(), "Too  many results.");
            }
        }

        QuickCheck::new()
            .tests(10)
            .quickcheck(prop as fn(_, _) -> _)
    }

    #[test]
    fn no_duplicates() {
        fn prop(mut iter: ClosestPeersIter, closer: ArbitraryPeerId) -> bool {
            let now = Instant::now();

            let closer = vec![closer.0];

            // A first peer reports a "closer" peer.
            let peer1 = match iter.next(now) {
                PeersIterState::Waiting(Some(p)) => p.into_owned(),
                _ => panic!("No peer."),
            };
            iter.on_success(&peer1, closer.clone());
            // Duplicate result from the same peer.
            iter.on_success(&peer1, closer.clone());

            // If there is a second peer, let it also report the same "closer" peer.
            match iter.next(now) {
                PeersIterState::Waiting(Some(p)) => {
                    let peer2 = p.into_owned();
                    assert!(iter.on_success(&peer2, closer.clone()))
                }
                PeersIterState::Finished => {}
                _ => panic!("Unexpectedly iter state."),
            };

            // The "closer" peer must only be in the iterator once.
            let n = iter
                .closest_peers
                .values()
                .filter(|e| e.key.preimage() == &closer[0])
                .count();
            assert_eq!(n, 1);

            true
        }

        QuickCheck::new()
            .tests(10)
            .quickcheck(prop as fn(_, _) -> _)
    }

    /// Advancing the clock must not expire a peer.
    ///
    /// go has no per-peer local deadline: the only one is
    /// `dhtReadMessageTimeout = 10s` (`internal/net/message_manager.go:28`),
    /// enforced by the request itself, and a peer becomes
    /// `PeerUnreachable` only when `queryPeer` fails (`query.go:428-450`).
    /// A local clock that expired peers here would drop a still-in-flight peer
    /// out of the β window and free an α slot early, letting more than α
    /// requests be outstanding — both impossible in go.
    #[test]
    fn clock_does_not_expire_a_peer() {
        fn prop(mut iter: ClosestPeersIter) -> bool {
            let mut now = Instant::now();
            let peer = iter
                .closest_peers
                .values()
                .next()
                .unwrap()
                .key
                .into_preimage();

            match iter.next(now) {
                PeersIterState::Waiting(Some(id)) => assert_eq!(&*id, &peer),
                _ => panic!(),
            }

            now += iter.config.peer_timeout;
            let _ = iter.next(now);

            let state = iter
                .closest_peers
                .values()
                .find(|p| p.key.preimage() == &peer)
                .map(|p| p.state)
                .expect("peer must stay in the iterator");
            assert!(
                matches!(state, PeerState::Waiting),
                "a clock advance must not change a peer's state: {state:?}"
            );

            // Only the RPC failure path transitions it, to go's
            // `PeerUnreachable`.
            assert!(iter.on_failure(&peer));
            let state = iter
                .closest_peers
                .values()
                .find(|p| p.key.preimage() == &peer)
                .map(|p| p.state)
                .expect("peer must still be tracked");
            assert!(matches!(state, PeerState::Failed));
            true
        }

        QuickCheck::new().tests(10).quickcheck(prop as fn(_) -> _)
    }

    #[test]
    fn without_success_try_up_to_k_peers() {
        fn prop(mut iter: ClosestPeersIter) {
            let now = Instant::now();

            for _ in 0..(usize::min(iter.closest_peers.len(), K_VALUE.get())) {
                match iter.next(now) {
                    PeersIterState::Waiting(Some(p)) => {
                        let peer = p.clone().into_owned();
                        iter.on_failure(&peer);
                    }
                    _ => panic!("Expected iterator to yield another peer to query."),
                }
            }

            assert_eq!(PeersIterState::Finished, iter.next(now));
        }

        QuickCheck::new().tests(10).quickcheck(prop as fn(_))
    }

    /// go never exceeds `alpha` in flight, in **any** state.
    ///
    /// ```go
    /// maxNumQueriesToSpawn := alpha - q.queryPeers.NumWaiting()
    /// ```
    ///
    /// (`query.go:311`). rust's stock iterator raises the bound to
    /// `max(num_results, parallelism)` while `Stalled`, which is twice the
    /// parallelism and twice the connections go ever has open. This test pins
    /// the go bound.
    #[test]
    fn capacity_is_go_alpha_in_every_state() {
        fn prop(mut iter: ClosestPeersIter) {
            let parallelism = iter.config.parallelism.get();
            for state in [State::Stalled, State::Iterating { no_progress: 0 }] {
                iter.state = state;
                for i in 0..parallelism {
                    iter.num_waiting = i;
                    assert!(
                        !iter.at_capacity(),
                        "{state:?}: not at capacity below alpha ({i}/{parallelism})",
                    );
                }
                iter.num_waiting = parallelism;
                assert!(iter.at_capacity(), "{state:?}: at capacity at alpha");
            }
        }

        QuickCheck::new().tests(10).quickcheck(prop as fn(_))
    }
}
