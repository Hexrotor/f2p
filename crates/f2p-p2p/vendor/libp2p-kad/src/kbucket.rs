// Copyright 2018 Parity Technologies (UK) Ltd.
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

//! Implementation of a Kademlia routing table as used by a single peer
//! participating in a Kademlia DHT.
//!
//! The entry point for the API of this module is a [`KBucketsTable`].
//!
//! ## Pending Insertions
//!
//! When the bucket associated with the `Key` of an inserted entry is full
//! but contains disconnected nodes, it accepts a [`PendingEntry`].
//! Pending entries are inserted lazily when their timeout is found to be expired
//! upon querying the `KBucketsTable`. When that happens, the `KBucketsTable` records
//! an [`AppliedPending`] result which must be consumed by calling [`take_applied_pending`]
//! regularly and / or after performing lookup operations like [`entry`] and [`closest`].
//!
//! [`entry`]: KBucketsTable::entry
//! [`closest`]: KBucketsTable::closest
//! [`AppliedPending`]: bucket::AppliedPending
//! [`take_applied_pending`]: KBucketsTable::take_applied_pending
//! [`PendingEntry`]: entry::PendingEntry

// [Implementation Notes]
//
// 1. Routing Table Layout
//
// The routing table is currently implemented as a fixed-size "array" of
// buckets, ordered by increasing distance relative to a local key
// that identifies the local peer. This is an often-used, simplified
// implementation that approximates the properties of the b-tree (or prefix tree)
// implementation described in the full paper [0], whereby buckets are split on-demand.
// This should be treated as an implementation detail, however, so that the
// implementation may change in the future without breaking the API.
//
// 2. Replacement Cache
//
// In this implementation, the "replacement cache" for unresponsive peers
// consists of a single entry per bucket. Furthermore, this implementation is
// currently tailored to connection-oriented transports, meaning that the
// "LRU"-based ordering of entries in a bucket is actually based on the last reported
// connection status of the corresponding peers, from least-recently (dis)connected to
// most-recently (dis)connected, and controlled through the `Entry` API. As a result,
// the nodes in the buckets are not reordered as a result of RPC activity, but only as a
// result of nodes being marked as connected or disconnected. In particular,
// if a bucket is full and contains only entries for peers that are considered
// connected, no pending entry is accepted. See the `bucket` submodule for
// further details.
//
// [0]: https://pdos.csail.mit.edu/~petar/papers/maymounkov-kademlia-lncs.pdf

mod bucket;
mod entry;
#[allow(clippy::ptr_offset_with_cast)]
#[allow(clippy::assign_op_pattern)]
mod key;

use std::{collections::VecDeque, num::NonZeroUsize, time::Duration};

use bucket::KBucket;
pub use bucket::NodeStatus;
pub use entry::*;
use rand::RngExt;
use smallvec::SmallVec;
use web_time::Instant;

/// Maximum number of k-buckets.
const NUM_BUCKETS: usize = 256;
/// The configuration for `KBucketsTable`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KBucketConfig {
    /// Maximal number of nodes that a bucket can contain.
    bucket_size: usize,
    /// Specifies the duration after creation of a [`PendingEntry`] after which
    /// it becomes eligible for insertion into a full bucket, replacing the
    /// least-recently (dis)connected node.
    pending_timeout: Duration,
}

impl Default for KBucketConfig {
    fn default() -> Self {
        KBucketConfig {
            bucket_size: K_VALUE.get(),
            pending_timeout: Duration::from_secs(60),
        }
    }
}

impl KBucketConfig {
    /// Modifies the maximal number of nodes that a bucket can contain.
    pub(crate) fn set_bucket_size(&mut self, bucket_size: NonZeroUsize) {
        self.bucket_size = bucket_size.get();
    }

    /// Modifies the duration after creation of a [`PendingEntry`] after which
    /// it becomes eligible for insertion into a full bucket, replacing the
    /// least-recently (dis)connected node.
    pub(crate) fn set_pending_timeout(&mut self, pending_timeout: Duration) {
        self.pending_timeout = pending_timeout;
    }
}

/// A `KBucketsTable` represents a Kademlia routing table.
#[derive(Debug, Clone)]
pub(crate) struct KBucketsTable<TKey, TVal> {
    /// The key identifying the local peer that owns the routing table.
    local_key: TKey,
    /// The buckets comprising the routing table.
    buckets: Vec<KBucket<TKey, TVal>>,
    /// The maximal number of nodes that a bucket can contain.
    bucket_size: usize,
    /// The list of evicted entries that have been replaced with pending
    /// entries since the last call to [`KBucketsTable::take_applied_pending`].
    applied_pending: VecDeque<AppliedPending<TKey, TVal>>,
    /// How many of the 256 `buckets` are in use, i.e. go's `len(rt.buckets)`.
    ///
    /// go's table starts with **one** bucket and only adds another when the
    /// last one overflows: `bucketIdForPeer` clamps every CPL at or above the
    /// bucket count into that last bucket (`go-libp2p-kbucket table.go:552-560`)
    /// and `nextBucket` splits it (`:403-416`). So a peer at a far CPL shares
    /// the last bucket's `K` slots with every other far peer, and the table
    /// stops growing at `K × bucket_count` entries.
    ///
    /// rust-libp2p instead maps every CPL to its own bucket out of a fixed 256,
    /// which admits up to `K × 256` peers. That is not a bigger table for the
    /// same peers — it is a table that keeps peers go would have rejected, and
    /// every one of them is a connection and a query candidate. The bench shows
    /// it directly: `conns ≈ table + 15` on both sides, and rust's table was
    /// 2-3× go's.
    bucket_count: usize,
}

/// A (type-safe) index into a `KBucketsTable`, i.e. a non-negative integer in the
/// interval `[0, NUM_BUCKETS)`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct BucketIndex(usize);

impl BucketIndex {
    /// Creates a new `BucketIndex` for a `Distance`.
    ///
    /// The given distance is interpreted as the distance from a `local_key` of
    /// a `KBucketsTable`. If the distance is zero, `None` is returned, in
    /// recognition of the fact that the only key with distance `0` to a
    /// `local_key` is the `local_key` itself, which does not belong in any
    /// bucket.
    fn new(d: &Distance) -> Option<BucketIndex> {
        d.ilog2().map(|i| BucketIndex(i as usize))
    }

    /// Gets the index value as an unsigned integer.
    fn get(&self) -> usize {
        self.0
    }

    /// Returns the minimum inclusive and maximum inclusive [`Distance`]
    /// included in the bucket for this index.
    fn range(&self) -> (Distance, Distance) {
        let min = Distance(U256::pow(U256::from(2), U256::from(self.0)));
        if self.0 == usize::from(u8::MAX) {
            (min, Distance(U256::MAX))
        } else {
            let max = Distance(U256::pow(U256::from(2), U256::from(self.0 + 1)) - 1);
            (min, max)
        }
    }

    /// Generates a random distance that falls into the bucket for this index.
    fn rand_distance(&self, rng: &mut impl rand::Rng) -> Distance {
        let mut bytes = [0u8; 32];
        let quot = self.0 / 8;
        for i in 0..quot {
            bytes[31 - i] = rng.random();
        }
        let rem = (self.0 % 8) as u32;
        let lower = usize::pow(2, rem);
        let upper = usize::pow(2, rem + 1);
        bytes[31 - quot] = rng.random_range(lower..upper) as u8;
        Distance(U256::from_big_endian(bytes.as_slice()))
    }
}

impl<TKey, TVal> KBucketsTable<TKey, TVal>
where
    TKey: Clone + AsRef<KeyBytes>,
    TVal: Clone,
{
    /// Creates a new, empty Kademlia routing table with entries partitioned
    /// into buckets as per the Kademlia protocol using the provided config.
    pub(crate) fn new(local_key: TKey, config: KBucketConfig) -> Self {
        KBucketsTable {
            local_key,
            buckets: (0..NUM_BUCKETS).map(|_| KBucket::new(config)).collect(),
            bucket_size: config.bucket_size,
            applied_pending: VecDeque::new(),
            // go's table starts with a single bucket (`table.go:113-118`).
            bucket_count: 1,
        }
    }

    /// The bucket a key at `distance` belongs to.
    ///
    /// libp2p numbers buckets by `ilog2(distance)` — bucket 0 holds the peers
    /// *closest* to us. go numbers them by CPL, which is the same number
    /// mirrored: `cpl = 255 - ilog2(distance)`, bucket 0 the farthest, and
    /// `bucketIdForPeer` clamps every CPL at or above the bucket count into the
    /// last bucket (`go-libp2p-kbucket table.go:552-560`). Mirroring the
    /// clamp is what matters: go's last bucket is the *near* end of the table,
    /// where peers are rare, so `nextBucket`'s recursion terminates after a few
    /// splits. Clamping libp2p's *far* end instead (the original misreading)
    /// funnels the most populous region into one bucket, and every split moves
    /// all K of them one index further until the table hits 256 buckets.
    fn index_for(&self, distance: &Distance) -> Option<BucketIndex> {
        let bits = distance.ilog2()? as usize;
        let cpl = (NUM_BUCKETS - 1 - bits).min(self.bucket_count - 1);
        Some(BucketIndex(NUM_BUCKETS - 1 - cpl))
    }

    /// Whether the last bucket in use holds peers at two or more distinct CPLs.
    ///
    /// go's `UsefulNewPeer` split test (`go-libp2p-kbucket table.go:153-165`):
    /// the peer belongs to the last bucket in use, and at least one peer
    /// already there has a **different CPL than the newcomer**. Splitting a
    /// bucket whose peers all share the newcomer's CPL moves nothing that
    /// separates the newcomer, so go rejects it; otherwise the split is what
    /// makes room.
    pub(crate) fn last_bucket_can_split(&self, peer: &libp2p_identity::PeerId) -> bool {
        if !self.peer_in_last_bucket(peer) {
            return false;
        }
        let key = Key::from(*peer);
        let cpl = self.local_key.as_ref().distance(&key).ilog2();
        self.buckets[NUM_BUCKETS - self.bucket_count]
            .iter()
            .any(|(n, _)| self.local_key.as_ref().distance(&n.key).ilog2() != cpl)
    }

    /// Number of buckets in use, equivalent to `len(rt.buckets)` in go-libp2p-kbucket.
    pub(crate) fn bucket_count(&self) -> usize {
        self.bucket_count
    }

    /// Whether the peer is filed into the last bucket currently in use, i.e. the
    /// one `nextBucket` would split.
    pub(crate) fn peer_in_last_bucket(&self, peer: &libp2p_identity::PeerId) -> bool {
        let key = Key::from(*peer);
        self.index_for(&self.local_key.as_ref().distance(&key))
            .is_some_and(|i| i.get() == NUM_BUCKETS - self.bucket_count)
    }

    /// go's `nextBucket` (`go-libp2p-kbucket table.go:406-419`) through
    /// `Bucket.split` (`bucket.go:134-152`): go's last bucket is bucket
    /// `len(buckets)-1` counting CPLs from the far end, and the split moves
    /// every peer with a *larger* CPL (i.e. closer to us) into the new bucket.
    /// In libp2p's mirrored numbering (`index = 255 - cpl`) that is the bucket
    /// at `NUM_BUCKETS - bucket_count`, and the peers that move are those at a
    /// *smaller* index — nearer to us — leaving the ones whose CPL equals the
    /// old bucket's.
    ///
    /// go repeats `nextBucket` while the new last bucket still overflows
    /// (`table.go:414-418`), and so does this.
    pub(crate) fn unfold_last_bucket(&mut self) {
        let start = self.bucket_count;
        while self.bucket_count < NUM_BUCKETS {
            let last = NUM_BUCKETS - self.bucket_count;
            let cpl_of = |n: &Node<TKey, TVal>| {
                self.local_key
                    .as_ref()
                    .distance(&n.key)
                    .ilog2()
                    .map(|bits| NUM_BUCKETS - 1 - bits as usize)
            };
            // Collect first: `remove` needs the old bucket mutably. The old
            // bucket keeps CPL == the new bucket index; the rest move one step
            // closer (`cpl > index` in go, `index < last` here).
            let movers: Vec<TKey> = self.buckets[last]
                .iter()
                .filter(|(n, _)| cpl_of(n).is_some_and(|cpl| cpl > NUM_BUCKETS - 1 - last))
                .map(|(n, _)| n.key.clone())
                .collect();

            self.bucket_count += 1;
            for key in movers {
                let Some((node, status, _)) = self.buckets[last].remove(&key) else {
                    continue;
                };
                // go's `split` moves every such peer unconditionally
                // (`bucket.go:134-152`); the new bucket cannot overflow here
                // because it was out of range before this call, so it is empty
                // and the old bucket held at most `bucket_size` peers.
                if !matches!(self.buckets[last - 1].insert(node, status), InsertResult::Inserted) {
                    debug_assert!(false, "newly unfolded bucket must accept a mover");
                }
            }
            // Stop once the new last bucket has room; otherwise unfold again.
            if self.buckets[last - 1].num_entries() < self.bucket_size {
                tracing::debug!(
                    buckets = format!("{} -> {}", start, self.bucket_count),
                    "unfolded the last bucket"
                );
                return;
            }
            // The new bucket is still full: the continued split operates on it,
            // which is `last - 1` in the next iteration.
        }
    }

    /// Returns the local key.
    pub(crate) fn local_key(&self) -> &TKey {
        &self.local_key
    }

    /// Returns an `Entry` for the given key, representing the state of the entry
    /// in the routing table.
    ///
    /// Returns `None` in case the key points to the local node.
    pub(crate) fn entry<'a>(&'a mut self, key: &'a TKey) -> Option<Entry<'a, TKey, TVal>> {
        let index = self.index_for(&self.local_key.as_ref().distance(key))?;

        let bucket = &mut self.buckets[index.get()];
        if let Some(applied) = bucket.apply_pending() {
            self.applied_pending.push_back(applied)
        }
        Some(Entry::new(bucket, key))
    }

    /// The number of entries the bucket holding `peer` currently has, and the
    /// table's capacity per bucket.
    ///
    /// `useful_new_peer` needs both without holding an `Entry`: taking the
    /// entry first would borrow the table mutably for the rest of the match.
    pub(crate) fn bucket_occupancy(
        &self,
        peer: &libp2p_identity::PeerId,
    ) -> Option<(usize, usize)> {
        let key = Key::from(*peer);
        let index = self.index_for(&self.local_key.as_ref().distance(&key))?;
        let bucket = self.buckets.get(index.get())?;
        Some((bucket.num_entries(), self.bucket_size))
    }

    /// Whether the bucket holding `peer` contains an entry flagged
    /// `replaceable`.
    ///
    /// go's `UsefulNewPeer` stage 2 (`go-libp2p-kbucket table.go:141-148`):
    ///
    /// ```go
    /// for e := bucket.list.Front(); e != nil; e = e.Next() {
    ///     if e.Value.(*PeerInfo).replaceable { return true }
    /// }
    /// ```
    pub(crate) fn bucket_has_replaceable(
        &self,
        peer: &libp2p_identity::PeerId,
    ) -> bool {
        let key = Key::from(*peer);
        self.index_for(&self.local_key.as_ref().distance(&key))
            .and_then(|i| self.buckets.get(i.get()))
            .is_some_and(|b| b.replaceable_key().is_some())
    }

    /// The maximum number of entries a single bucket may hold (K).
    pub(crate) fn bucket_size(&self) -> usize {
        self.bucket_size
    }

    /// go's `bucket.pushFront` on a full bucket (`go-libp2p-kbucket
    /// table.go:285-292`): the newcomer is appended **before** the victim is
    /// removed, so the bucket temporarily holds `capacity + 1`.
    ///
    /// go's `addPeer` accepts the newcomer this way whenever a replaceable
    /// peer exists (`:279-298`), and the eviction is unconditional — go never
    /// runs rust's "pending insertion" alternative, where a newcomer only
    /// replaces the least-recently connected peer after a 60 s timeout. Returns
    /// whether the key maps into a bucket (it never maps to the local key).
    pub(crate) fn push_front_over_capacity(
        &mut self,
        key: &TKey,
        value: TVal,
        status: NodeStatus,
        replaceable: bool,
    ) -> bool {
        let Some(index) = self.index_for(&self.local_key.as_ref().distance(key)) else {
            return false;
        };
        self.buckets[index.get()].push_over_capacity(
            Node {
                key: key.clone(),
                value,
                replaceable,
            },
            status,
        );
        true
    }

    /// go's `RoutingTable.NearestPeers` (`go-libp2p-kbucket table.go:443-505`),
    /// the seed selector every go lookup starts from
    /// (`go-libp2p-kad-dht query.go:177-179`).
    ///
    /// go selects buckets explicitly rather than walking them by distance:
    ///
    /// 1. the **target's CPL bucket**, whose peers share `cpl + 1` bits with the
    ///    target (`table.go:464`);
    /// 2. every bucket to its right — the ones holding exactly `cpl` shared
    ///    bits — but only while still short of `count` (`table.go:474-478`);
    /// 3. then buckets to its left, one at a time, each sharing one fewer bit,
    ///    stopping the moment `count` is reached (`table.go:487-489`);
    /// 4. finally the whole union is sorted by **distance to the target** and
    ///    truncated to `count` (`table.go:492-497`).
    ///
    /// Step 4 is what makes this different from a per-bucket walk: the sort is
    /// global, so a peer from a bucket visited later can still come first. The
    /// earlier rust implementation enumerated buckets in bit-walk order and
    /// sorted *within* each bucket, which is a different selection and a
    /// different order — and with go's CPL-clamped numbering it visited buckets
    /// that no longer corresponded to the distances it assumed.
    ///
    /// `target` is compared to each peer's key by XOR distance; the bucket
    /// numbering is go's CPL, translated to this table's mirrored index exactly
    /// as [`Self::index_for`] does.
    pub(crate) fn nearest_peers<K>(&mut self, target: &K, count: usize) -> Vec<TKey>
    where
        K: AsRef<KeyBytes>,
    {
        if count == 0 {
            return Vec::new();
        }
        // go: `cpl := CommonPrefixLen(id, rt.local)`, clamped into the last
        // bucket (`table.go:448-456`). `BucketIndex::new` is `ilog2`, the mirror
        // of CPL, so the local distance gives the same number. `ilog2` is `None`
        // for distance zero — target == local key — where go's `CommonPrefixLen`
        // is the full width and the clamp lands it in the last bucket.
        let target_bytes = target.as_ref();
        let local_distance = self.local_key.as_ref().distance(target);
        let target_cpl = match local_distance.ilog2() {
            Some(bits) => (NUM_BUCKETS - 1 - bits as usize).min(self.bucket_count - 1),
            None => self.bucket_count - 1,
        };

        // go's bucket `i` is this table's `NUM_BUCKETS - 1 - i`; only the first
        // `bucket_count` of go's buckets exist at all.
        let index_of = |cpl: usize| NUM_BUCKETS - 1 - cpl;
        let bucket_count = self.bucket_count;
        let buckets = &self.buckets;

        let mut picked: Vec<(Distance, TKey)> = Vec::with_capacity(count + self.bucket_size);
        let push_bucket = |cpl: usize, picked: &mut Vec<(Distance, TKey)>| {
            if cpl >= bucket_count {
                return;
            }
            for (node, _) in buckets[index_of(cpl)].iter() {
                let key = node.key.clone();
                let d = target_bytes.distance(key.as_ref());
                picked.push((d, key));
            }
        };

        // 1. the target's own CPL bucket (`table.go:464`).
        push_bucket(target_cpl, &mut picked);

        // 2. buckets to its right, all at once, while short (`table.go:474-478`).
        if picked.len() < count {
            for cpl in target_cpl + 1..bucket_count {
                push_bucket(cpl, &mut picked);
            }
        }

        // 3. buckets to its left, one at a time, until `count` is reached
        //    (`table.go:487-489`). go's loop is `for i := cpl - 1; i >= 0; i--`
        //    and its condition is `pds.Len() < count`.
        let mut cpl = target_cpl;
        while cpl > 0 && picked.len() < count {
            cpl -= 1;
            push_bucket(cpl, &mut picked);
        }

        // 4. sort the union by distance to the target and truncate
        //    (`table.go:492-497`). `Distance` is the big-endian XOR, so its
        //    `Ord` is go's `distance.compare`.
        picked.sort_by(|a, b| a.0.cmp(&b.0));
        picked.truncate(count);
        picked.into_iter().map(|(_, k)| k).collect()
    }

    /// go's `NearestPeers` again, but keeping each entry's value and status.
    ///
    /// The inbound FIND_NODE / FIND_PEER handler answers with addresses
    /// (`handlers.go:134-166`), and go fills them straight from the routing
    /// table entry. `nearest_peers` returns only keys, so this is the same
    /// selection with the payload attached.
    pub(crate) fn nearest_entry_views<K>(&mut self, target: &K, count: usize) -> Vec<EntryView<TKey, TVal>>
    where
        K: AsRef<KeyBytes>,
    {
        if count == 0 {
            return Vec::new();
        }
        let target_bytes = target.as_ref();
        let local_distance = self.local_key.as_ref().distance(target);
        // `ilog2` is `None` for distance zero, i.e. target == local key. go's
        // `CommonPrefixLen` returns the full width there, which the clamp turns
        // into the last bucket (`table.go:454-456`), so it is not bucket 0.
        let target_cpl = match local_distance.ilog2() {
            Some(bits) => (NUM_BUCKETS - 1 - bits as usize).min(self.bucket_count - 1),
            None => self.bucket_count - 1,
        };
        let index_of = |cpl: usize| NUM_BUCKETS - 1 - cpl;

        let mut picked: Vec<(Distance, EntryView<TKey, TVal>)> =
            Vec::with_capacity(count + self.bucket_size);
        {
            let buckets = &self.buckets;
            let bucket_count = self.bucket_count;
            let push = |cpl: usize, picked: &mut Vec<(Distance, EntryView<TKey, TVal>)>| {
                if cpl >= bucket_count {
                    return;
                }
                for (node, status) in buckets[index_of(cpl)].iter() {
                    let d = target_bytes.distance(node.key.as_ref());
                    picked.push((
                        d,
                        EntryView {
                            node: node.clone(),
                            status,
                        },
                    ));
                }
            };
            push(target_cpl, &mut picked);
            if picked.len() < count {
                for cpl in target_cpl + 1..bucket_count {
                    push(cpl, &mut picked);
                }
            }
            let mut cpl = target_cpl;
            while cpl > 0 && picked.len() < count {
                cpl -= 1;
                push(cpl, &mut picked);
            }
        }
        picked.sort_by(|a, b| a.0.cmp(&b.0));
        picked.truncate(count);
        picked.into_iter().map(|(_, v)| v).collect()
    }

    /// Returns an iterator over all buckets.
    ///
    /// The buckets are ordered by proximity to the `local_key`, i.e. the first
    /// bucket is the closest bucket (containing at most one key).
    pub(crate) fn iter(&mut self) -> impl Iterator<Item = KBucketRef<'_, TKey, TVal>> + '_ {
        let applied_pending = &mut self.applied_pending;
        self.buckets.iter_mut().enumerate().map(move |(i, b)| {
            if let Some(applied) = b.apply_pending() {
                applied_pending.push_back(applied)
            }
            KBucketRef {
                index: BucketIndex(i),
                bucket: b,
            }
        })
    }

    /// Returns the bucket for the distance to the given key.
    ///
    /// Returns `None` if the given key refers to the local key.
    pub(crate) fn bucket<K>(&mut self, key: &K) -> Option<KBucketRef<'_, TKey, TVal>>
    where
        K: AsRef<KeyBytes>,
    {
        let d = self.local_key.as_ref().distance(key);
        if let Some(index) = self.index_for(&d) {
            let bucket = &mut self.buckets[index.0];
            if let Some(applied) = bucket.apply_pending() {
                self.applied_pending.push_back(applied)
            }
            Some(KBucketRef { bucket, index })
        } else {
            None
        }
    }

    /// Consumes the next applied pending entry, if any.
    ///
    /// When an entry is attempted to be inserted and the respective bucket is full,
    /// it may be recorded as pending insertion after a timeout, see [`InsertResult::Pending`].
    ///
    /// If the oldest currently disconnected entry in the respective bucket does not change
    /// its status until the timeout of pending entry expires, it is evicted and
    /// the pending entry inserted instead. These insertions of pending entries
    /// happens lazily, whenever the `KBucketsTable` is accessed, and the corresponding
    /// buckets are updated accordingly. The fact that a pending entry was applied is
    /// recorded in the `KBucketsTable` in the form of `AppliedPending` results, which must be
    /// consumed by calling this function.
    pub(crate) fn take_applied_pending(&mut self) -> Option<AppliedPending<TKey, TVal>> {
        self.applied_pending.pop_front()
    }

    /// The key of a `replaceable` peer in the bucket `peer` belongs to, if any.
    ///
    /// go's `bucket.min(func(p1, p2) bool { return p1.replaceable })`
    /// (`go-libp2p-kbucket table.go:275-277`) followed by the `.replaceable`
    /// re-check at `:279`.
    pub(crate) fn replaceable_in_bucket_of(
        &self,
        peer: &libp2p_identity::PeerId,
    ) -> Option<TKey> {
        let key = Key::from(*peer);
        let index = self.index_for(&self.local_key.as_ref().distance(&key))?;
        self.buckets
            .get(index.get())
            .and_then(|b| b.replaceable_key().cloned())
    }

    /// Removes the peer with the given key from the table, wherever it is.
    ///
    /// Mirrors go's `removePeer` (`table.go:376-405`): the peer is removed
    /// from its bucket, then trailing empty buckets are dropped.
    pub(crate) fn remove_key(&mut self, key: &TKey) -> bool {
        let Some(index) = self.index_for(&self.local_key.as_ref().distance(key)) else {
            return false;
        };
        let removed = self.buckets[index.get()].remove(key).is_some();
        if removed {
            self.compact_buckets();
        }
        removed
    }

    /// go's `removePeer`'s trailing-bucket cleanup (`go-libp2p-kbucket
    /// table.go:383-398`):
    ///
    /// ```go
    /// for {
    ///     lastBucketIndex := len(rt.buckets) - 1
    ///     if len(rt.buckets) > 1 && rt.buckets[lastBucketIndex].len() == 0 {
    ///         rt.buckets = rt.buckets[:lastBucketIndex]
    ///     } else if len(rt.buckets) >= 2 && rt.buckets[lastBucketIndex-1].len() == 0 {
    ///         rt.buckets[lastBucketIndex-1] = rt.buckets[lastBucketIndex]
    ///         rt.buckets = rt.buckets[:lastBucketIndex]
    ///     } else {
    ///         break
    ///     }
    /// }
    /// ```
    ///
    /// Losing the last bucket shrinks the table: `bucketIdForPeer`'s clamp
    /// (`:556-564`) and `nextBucket`'s target both move one bucket farther
    /// from us. In this table's mirrored numbering go's bucket `j` is index
    /// `NUM_BUCKETS - 1 - j`, so go's last bucket is at
    /// `NUM_BUCKETS - bucket_count` and its second-last at
    /// `NUM_BUCKETS - bucket_count + 1`; dropping an empty last bucket is
    /// `bucket_count -= 1`, and the second-last case moves the last bucket's
    /// contents into that slot (a `swap`) before shrinking.
    pub(crate) fn compact_buckets(&mut self) {
        loop {
            let last = NUM_BUCKETS - self.bucket_count;
            if self.bucket_count > 1 && self.buckets[last].num_entries() == 0 {
                self.bucket_count -= 1;
                continue;
            }
            if self.bucket_count >= 2 {
                let second_last = last + 1;
                if self.buckets[second_last].num_entries() == 0 {
                    self.buckets.swap(last, second_last);
                    self.bucket_count -= 1;
                    continue;
                }
            }
            break;
        }
    }

    /// go's `MarkAllPeersIrreplaceable` (`table.go:307-320`): clears the
    /// `replaceable` flag on every entry, closing the bootstrap window for
    /// good.
    pub(crate) fn mark_all_irreplaceable(&mut self) {
        for bucket in self.buckets.iter_mut().take(self.bucket_count) {
            bucket.mark_all_irreplaceable();
        }
    }

    /// go's `RoutingTable.maxCommonPrefix()` (`go-libp2p-kbucket table.go:568-578`):
    /// the largest CPL any entry shares with the local key.
    ///
    /// go walks its buckets with `slices.Backward` — from the last one, the
    /// neighbour of the local key, towards the far end — and returns the first
    /// non-empty bucket's own maximum. In this table's mirrored numbering go's
    /// bucket `j` is index `NUM_BUCKETS - 1 - j`, so that walk ascends the
    /// array from `NUM_BUCKETS - bucket_count` to `NUM_BUCKETS - 1`.
    pub(crate) fn max_common_prefix(&self) -> usize {
        for idx in (NUM_BUCKETS - self.bucket_count)..NUM_BUCKETS {
            let bucket = &self.buckets[idx];
            if bucket.num_entries() == 0 {
                continue;
            }
            return bucket
                .iter()
                .filter_map(|(n, _)| self.local_key.as_ref().distance(&n.key).ilog2())
                .map(|bits| NUM_BUCKETS - 1 - bits as usize)
                .max()
                .unwrap_or(0);
        }
        0
    }

    /// go's `RoutingTable.NPeersForCpl` (`go-libp2p-kbucket table.go:103-121`).
    ///
    /// go counts exactly the peers whose CPL equals `cpl`; the last bucket is a
    /// mixed bag, so it filters there instead of returning its length.
    pub(crate) fn n_peers_for_cpl(&self, cpl: usize) -> usize {
        if cpl >= self.bucket_count - 1 {
            let bucket = &self.buckets[NUM_BUCKETS - self.bucket_count];
            return bucket
                .iter()
                .filter(|(n, _)| {
                    self.local_key.as_ref().distance(&n.key).ilog2()
                        .is_some_and(|bits| NUM_BUCKETS - 1 - bits as usize == cpl)
                })
                .count();
        }
        self.buckets[NUM_BUCKETS - 1 - cpl].num_entries()
    }

    /// go's `RoutingTable.Size()` (`table.go:508-516`).
    pub(crate) fn count_all_entries(&self) -> usize {
        self.buckets
            .iter()
            .take(self.bucket_count)
            .map(|b| b.num_entries())
            .sum()
    }

    /// Returns an iterator over the keys closest to `target`, ordered by
    /// increasing distance.
    ///
    /// Retained for the crate's own tests, which compare it against
    /// `nearest_peers`. The lookup paths all go through `nearest_peers`, which
    /// is go's selector.
    #[allow(dead_code)]
    pub(crate) fn closest_keys<'a, T>(
        &'a mut self,
        target: &'a T,
    ) -> impl Iterator<Item = TKey> + 'a
    where
        T: AsRef<KeyBytes>,
    {
        let distance = self.local_key.as_ref().distance(target);
        let bucket_size = self.bucket_size;
        ClosestIter {
            target,
            iter: None,
            table: self,
            buckets_iter: ClosestBucketsIter::new(distance),
            fmap: |(n, _status): (&Node<TKey, TVal>, NodeStatus)| n.key.clone(),
            bucket_size,
        }
    }

    /// Returns an iterator over the nodes closest to the `target` key, ordered by
    /// increasing distance.
    #[allow(dead_code)]
    pub(crate) fn closest<'a, T>(
        &'a mut self,
        target: &'a T,
    ) -> impl Iterator<Item = EntryView<TKey, TVal>> + 'a
    where
        T: Clone + AsRef<KeyBytes>,
        TVal: Clone,
    {
        let distance = self.local_key.as_ref().distance(target);
        let bucket_size = self.bucket_size;
        ClosestIter {
            target,
            iter: None,
            table: self,
            buckets_iter: ClosestBucketsIter::new(distance),
            fmap: |(n, status): (&Node<TKey, TVal>, NodeStatus)| EntryView {
                node: n.clone(),
                status,
            },
            bucket_size,
        }
    }

    /// Counts the number of nodes between the local node and the node
    /// closest to `target`.
    ///
    /// The number of nodes between the local node and the target are
    /// calculated by backtracking from the target towards the local key.
    pub(crate) fn count_nodes_between<T>(&mut self, target: &T) -> usize
    where
        T: AsRef<KeyBytes>,
    {
        let local_key = self.local_key.clone();
        let distance = target.as_ref().distance(&local_key);
        let mut iter = ClosestBucketsIter::new(distance).take_while(|i| i.get() != 0);
        if let Some(i) = iter.next() {
            let num_first = self.buckets[i.get()]
                .iter()
                .filter(|(n, _)| n.key.as_ref().distance(&local_key) <= distance)
                .count();
            let num_rest: usize = iter.map(|i| self.buckets[i.get()].num_entries()).sum();
            num_first + num_rest
        } else {
            0
        }
    }
}

/// An iterator over (some projection of) the closest entries in a
/// `KBucketsTable` w.r.t. some target `Key`.
struct ClosestIter<'a, TTarget, TKey, TVal, TMap, TOut> {
    /// A reference to the target key whose distance to the local key determines
    /// the order in which the buckets are traversed. The resulting
    /// array from projecting the entries of each bucket using `fmap` is
    /// sorted according to the distance to the target.
    target: &'a TTarget,
    /// A reference to all buckets of the `KBucketsTable`.
    table: &'a mut KBucketsTable<TKey, TVal>,
    /// The iterator over the bucket indices in the order determined by the
    /// distance of the local key to the target.
    buckets_iter: ClosestBucketsIter,
    /// The iterator over the entries in the currently traversed bucket.
    iter: Option<ClosestIterBuffer<TOut>>,
    /// The projection function / mapping applied on each bucket as
    /// it is encountered, producing the next `iter`ator.
    fmap: TMap,
    /// The maximal number of nodes that a bucket can contain.
    bucket_size: usize,
}

/// An iterator over the bucket indices, in the order determined by the `Distance` of
/// a target from the `local_key`, such that the entries in the buckets are incrementally
/// further away from the target, starting with the bucket covering the target.
struct ClosestBucketsIter {
    /// The distance to the `local_key`.
    distance: Distance,
    /// The current state of the iterator.
    state: ClosestBucketsIterState,
}

/// Operating states of a `ClosestBucketsIter`.
enum ClosestBucketsIterState {
    /// The starting state of the iterator yields the first bucket index and
    /// then transitions to `ZoomIn`.
    Start(BucketIndex),
    /// The iterator "zooms in" to yield the next bucket containing nodes that
    /// are incrementally closer to the local node but further from the `target`.
    /// These buckets are identified by a `1` in the corresponding bit position
    /// of the distance bit string. When bucket `0` is reached, the iterator
    /// transitions to `ZoomOut`.
    ZoomIn(BucketIndex),
    /// Once bucket `0` has been reached, the iterator starts "zooming out"
    /// to buckets containing nodes that are incrementally further away from
    /// both the local key and the target. These are identified by a `0` in
    /// the corresponding bit position of the distance bit string. When bucket
    /// `255` is reached, the iterator transitions to state `Done`.
    ZoomOut(BucketIndex),
    /// The iterator is in this state once it has visited all buckets.
    Done,
}

impl ClosestBucketsIter {
    fn new(distance: Distance) -> Self {
        let state = match BucketIndex::new(&distance) {
            Some(i) => ClosestBucketsIterState::Start(i),
            None => ClosestBucketsIterState::Start(BucketIndex(0)),
        };
        Self { distance, state }
    }

    fn next_in(&self, i: BucketIndex) -> Option<BucketIndex> {
        (0..i.get()).rev().find_map(|i| {
            if self.distance.0.bit(i) {
                Some(BucketIndex(i))
            } else {
                None
            }
        })
    }

    fn next_out(&self, i: BucketIndex) -> Option<BucketIndex> {
        (i.get() + 1..NUM_BUCKETS).find_map(|i| {
            if !self.distance.0.bit(i) {
                Some(BucketIndex(i))
            } else {
                None
            }
        })
    }
}

impl Iterator for ClosestBucketsIter {
    type Item = BucketIndex;

    fn next(&mut self) -> Option<Self::Item> {
        match self.state {
            ClosestBucketsIterState::Start(i) => {
                self.state = ClosestBucketsIterState::ZoomIn(i);
                Some(i)
            }
            ClosestBucketsIterState::ZoomIn(i) => {
                if let Some(i) = self.next_in(i) {
                    self.state = ClosestBucketsIterState::ZoomIn(i);
                    Some(i)
                } else {
                    let i = BucketIndex(0);
                    self.state = ClosestBucketsIterState::ZoomOut(i);
                    Some(i)
                }
            }
            ClosestBucketsIterState::ZoomOut(i) => {
                if let Some(i) = self.next_out(i) {
                    self.state = ClosestBucketsIterState::ZoomOut(i);
                    Some(i)
                } else {
                    self.state = ClosestBucketsIterState::Done;
                    None
                }
            }
            ClosestBucketsIterState::Done => None,
        }
    }
}

impl<TTarget, TKey, TVal, TMap, TOut> Iterator for ClosestIter<'_, TTarget, TKey, TVal, TMap, TOut>
where
    TTarget: AsRef<KeyBytes>,
    TKey: Clone + AsRef<KeyBytes>,
    TVal: Clone,
    TMap: Fn((&Node<TKey, TVal>, NodeStatus)) -> TOut,
    TOut: AsRef<KeyBytes>,
{
    type Item = TOut;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (mut buffer, bucket_index) = if let Some(mut iter) = self.iter.take() {
                if let Some(next) = iter.next() {
                    self.iter = Some(iter);
                    return Some(next);
                }

                let bucket_index = self.buckets_iter.next()?;

                // Reusing the same buffer so if there were any allocation, it only happen once over
                // a `ClosestIter` life.
                iter.buffer.clear();

                (iter.buffer, bucket_index)
            } else {
                let bucket_index = self.buckets_iter.next()?;

                // Allocation only occurs if `kbucket_size` is greater than `K_VALUE`.
                (SmallVec::with_capacity(self.bucket_size), bucket_index)
            };

            let bucket = &mut self.table.buckets[bucket_index.get()];
            if let Some(applied) = bucket.apply_pending() {
                self.table.applied_pending.push_back(applied)
            }

            buffer.extend(
                bucket
                    .iter()
                    .take(self.bucket_size)
                    .map(|e| (self.fmap)(e))
                    .map(Some),
            );
            buffer.sort_by(|a, b| {
                let a = a.as_ref().expect("just initialized");
                let b = b.as_ref().expect("just initialized");
                self.target
                    .as_ref()
                    .distance(a.as_ref())
                    .cmp(&self.target.as_ref().distance(b.as_ref()))
            });

            self.iter = Some(ClosestIterBuffer::new(buffer));
        }
    }
}

struct ClosestIterBuffer<TOut> {
    buffer: SmallVec<[Option<TOut>; K_VALUE.get()]>,
    index: usize,
}

impl<TOut> ClosestIterBuffer<TOut> {
    fn new(buffer: SmallVec<[Option<TOut>; K_VALUE.get()]>) -> Self {
        Self { buffer, index: 0 }
    }
}

impl<TOut> Iterator for ClosestIterBuffer<TOut> {
    type Item = TOut;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.buffer.get_mut(self.index)?;
        self.index += 1;
        entry.take()
    }
}

/// A reference to a bucket.
pub struct KBucketRef<'a, TKey, TVal> {
    index: BucketIndex,
    bucket: &'a mut KBucket<TKey, TVal>,
}

impl<'a, TKey, TVal> KBucketRef<'a, TKey, TVal>
where
    TKey: Clone + AsRef<KeyBytes>,
    TVal: Clone,
{
    /// Returns the minimum inclusive and maximum inclusive distance for
    /// this bucket.
    pub fn range(&self) -> (Distance, Distance) {
        self.index.range()
    }

    /// The common-prefix length this bucket covers, i.e. go's `CPL`
    /// (`go-libp2p-kbucket table_refresh.go:18-30`).
    ///
    /// go tracks a refresh timestamp per CPL; this is what lets the wrapper
    /// reproduce `rtrefresh` without a second routing table. Buckets are
    /// numbered by `ilog2(distance)` here, the mirror of CPL, so the conversion
    /// goes through `NUM_BUCKETS - 1`.
    pub fn cpl(&self) -> usize {
        NUM_BUCKETS - 1 - self.index.get()
    }

    /// Checks whether the bucket is empty.
    pub fn is_empty(&self) -> bool {
        self.num_entries() == 0
    }

    /// Returns the number of entries in the bucket.
    pub fn num_entries(&self) -> usize {
        self.bucket.num_entries()
    }

    /// Returns true if the bucket has a pending node.
    pub fn has_pending(&self) -> bool {
        self.bucket.pending().is_some_and(|n| !n.is_ready())
    }

    /// Tests whether the given distance falls into this bucket.
    pub fn contains(&self, d: &Distance) -> bool {
        BucketIndex::new(d).is_some_and(|i| i == self.index)
    }

    /// Generates a random distance that falls into this bucket.
    ///
    /// Together with a known key `a` (e.g. the local key), a random distance `d` for
    /// this bucket w.r.t `k` gives rise to the corresponding (random) key `b` s.t.
    /// the XOR distance between `a` and `b` is `d`. In other words, it gives
    /// rise to a random key falling into this bucket. See [`key::Key::for_distance`].
    pub fn rand_distance(&self, rng: &mut impl rand::Rng) -> Distance {
        self.index.rand_distance(rng)
    }

    /// Returns an iterator over the entries in the bucket.
    pub fn iter(&'a self) -> impl Iterator<Item = EntryRefView<'a, TKey, TVal>> {
        self.bucket.iter().map(move |(n, status)| EntryRefView {
            node: NodeRefView {
                key: &n.key,
                value: &n.value,
            },
            status,
        })
    }
}

#[cfg(test)]
mod tests {
    use libp2p_identity::PeerId;
    use quickcheck::*;
    use crate::test_util::GenRange;

    use super::*;

    type TestTable = KBucketsTable<KeyBytes, ()>;

    impl Arbitrary for TestTable {
        fn arbitrary(g: &mut Gen) -> TestTable {
            let local_key = Key::from(PeerId::random());
            let timeout = Duration::from_secs(g.random_range(1..360));
            let mut config = KBucketConfig::default();
            config.set_pending_timeout(timeout);
            let bucket_size = config.bucket_size;
            let mut table = TestTable::new(local_key.into(), config);
            let mut num_total = g.random_range(0..100);
            for (i, b) in &mut table.buckets.iter_mut().enumerate().rev() {
                let ix = BucketIndex(i);
                let num = g.random_range(0..usize::min(bucket_size, num_total) + 1);
                num_total -= num;
                for _ in 0..num {
                    let distance = ix.rand_distance(&mut rand::rng());
                    let key = local_key.for_distance(distance);
                    let node = Node { key, value: (), replaceable: false };
                    let status = NodeStatus::arbitrary(g);
                    match b.insert(node, status) {
                        InsertResult::Inserted => {}
                        _ => panic!(),
                    }
                }
            }
            table
        }
    }

    #[test]
    fn buckets_are_non_overlapping_and_exhaustive() {
        let local_key = Key::from(PeerId::random());
        let timeout = Duration::from_secs(0);
        let mut config = KBucketConfig::default();
        config.set_pending_timeout(timeout);
        let mut table = KBucketsTable::<KeyBytes, ()>::new(local_key.into(), config);

        let mut prev_max = U256::from(0);

        for bucket in table.iter() {
            let (min, max) = bucket.range();
            assert_eq!(Distance(prev_max + U256::from(1)), min);
            prev_max = max.0;
        }

        assert_eq!(U256::MAX, prev_max);
    }

    #[test]
    fn bucket_contains_range() {
        fn prop(ix: u8) {
            let index = BucketIndex(ix as usize);
            let mut config = KBucketConfig::default();
            config.set_pending_timeout(Duration::from_secs(0));
            let mut bucket = KBucket::<Key<PeerId>, ()>::new(config);
            let bucket_ref = KBucketRef {
                index,
                bucket: &mut bucket,
            };

            let (min, max) = bucket_ref.range();

            assert!(min <= max);

            assert!(bucket_ref.contains(&min));
            assert!(bucket_ref.contains(&max));

            if min != Distance(0.into()) {
                // ^ avoid underflow
                assert!(!bucket_ref.contains(&Distance(min.0 - 1)));
            }

            if max != Distance(U256::MAX) {
                // ^ avoid overflow
                assert!(!bucket_ref.contains(&Distance(max.0 + 1)));
            }
        }

        quickcheck(prop as fn(_));
    }

    #[test]
    fn rand_distance() {
        fn prop(ix: u8) -> bool {
            let d = BucketIndex(ix as usize).rand_distance(&mut rand::rng());
            let n = d.0;
            let b = U256::from(2);
            let e = U256::from(ix);
            let lower = b.pow(e);
            let upper = b.checked_pow(e + U256::from(1)).unwrap_or(U256::MAX) - U256::from(1);
            lower <= n && n <= upper
        }
        quickcheck(prop as fn(_) -> _);
    }

    #[test]
    fn entry_inserted() {
        let local_key = Key::from(PeerId::random());
        let other_id = Key::from(PeerId::random());

        let mut table = KBucketsTable::<_, ()>::new(local_key, KBucketConfig::default());
        if let Some(Entry::Absent(entry)) = table.entry(&other_id) {
            match entry.insert((), NodeStatus::Connected, false) {
                InsertResult::Inserted => (),
                _ => panic!(),
            }
        } else {
            panic!()
        }

        let res = table.closest_keys(&other_id).collect::<Vec<_>>();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0], other_id);
    }

    #[test]
    fn entry_self() {
        let local_key = Key::from(PeerId::random());
        let mut table = KBucketsTable::<_, ()>::new(local_key, KBucketConfig::default());

        assert!(table.entry(&local_key).is_none())
    }

    #[test]
    fn closest() {
        // go's `TestTableFindMultipleBuckets`
        // (`go-libp2p-kbucket table_test.go:615-660`): peers are inserted one
        // at a time; a full **last** bucket is split and the insert retried
        // (`table.go:249-269`), and a peer that still does not fit is rejected
        // (`table.go:300-304`). `NearestPeers` must then return the same order
        // as a full-table sort.
        //
        // The split is manual because this exercises the low-level `Entry`
        // API: go's `TryAddPeer` performs it inside `addPeer`, while the
        // behaviour's `add_address` is the caller that mirrors it here.
        let local_key = Key::from(PeerId::random());
        let mut table = KBucketsTable::<_, ()>::new(local_key, KBucketConfig::default());
        let mut peers = Vec::new();
        for _ in 0..100 {
            let key = Key::from(PeerId::random());
            let inserted = match table.entry(&key) {
                Some(Entry::Absent(e)) => {
                    matches!(e.insert((), NodeStatus::Connected, false), InsertResult::Inserted)
                }
                _ => panic!("entry exists"),
            };
            if inserted {
                peers.push(key);
                continue;
            }
            if table.peer_in_last_bucket(key.preimage()) {
                table.unfold_last_bucket();
                if let Some(Entry::Absent(e)) = table.entry(&key)
                    && matches!(e.insert((), NodeStatus::Connected, false), InsertResult::Inserted)
                {
                    peers.push(key);
                }
            }
        }

        for _ in 0..10 {
            let target_key = Key::from(PeerId::random());
            let mut expected = peers.clone();
            expected.sort_by_key(|k| k.distance(&target_key));

            let keys = table.nearest_peers(&target_key, K_VALUE.get());
            assert_eq!(keys.len(), usize::min(K_VALUE.get(), peers.len()));
            assert_eq!(keys, expected[..keys.len()]);

            let all = table.nearest_peers(&target_key, peers.len());
            assert_eq!(all, expected);
        }
    }

    #[test]
    fn applied_pending() {
        let local_key = Key::from(PeerId::random());
        let mut config = KBucketConfig::default();
        config.set_pending_timeout(Duration::from_millis(1));
        let mut table = KBucketsTable::<_, ()>::new(local_key, config);
        let expected_applied;
        let full_bucket_index;
        loop {
            let key = Key::from(PeerId::random());
            if let Some(Entry::Absent(e)) = table.entry(&key) {
                match e.insert((), NodeStatus::Disconnected, false) {
                    InsertResult::Full => {
                        if let Some(Entry::Absent(e)) = table.entry(&key) {
                            match e.insert((), NodeStatus::Connected, false) {
                                InsertResult::Pending { disconnected } => {
                                    expected_applied = AppliedPending {
                                        inserted: Node { key, value: (), replaceable: false },
                                        evicted: Some(Node {
                                            key: disconnected,
                                            value: (),
                                            replaceable: false,
                                        }),
                                    };
                                    // The bucket the key is actually filed into.
                                    // `index_for` clamps every CPL at or above
                                    // the bucket count into the last bucket in
                                    // use (go's `bucketIdForPeer`,
                                    // `go-libp2p-kbucket table.go:556-563`), so
                                    // the plain `ilog2` index `BucketIndex::new`
                                    // names a bucket the peer can never occupy.
                                    full_bucket_index = table
                                        .index_for(&key.distance(&local_key))
                                        .expect("the peer is not the local key");
                                    break;
                                }
                                _ => panic!(),
                            }
                        } else {
                            panic!()
                        }
                    }
                    _ => continue,
                }
            } else {
                panic!("entry exists")
            }
        }

        // Expire the timeout for the pending entry on the full bucket.`
        let full_bucket = &mut table.buckets[full_bucket_index.get()];
        let elapsed = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        full_bucket.pending_mut().unwrap().set_ready_at(elapsed);

        match table.entry(&expected_applied.inserted.key) {
            Some(Entry::Present(_, NodeStatus::Connected)) => {}
            x => panic!("Unexpected entry: {x:?}"),
        }

        match table.entry(&expected_applied.evicted.as_ref().unwrap().key) {
            Some(Entry::Absent(_)) => {}
            x => panic!("Unexpected entry: {x:?}"),
        }

        assert_eq!(Some(expected_applied), table.take_applied_pending());
        assert_eq!(None, table.take_applied_pending());
    }

    #[test]
    fn count_nodes_between() {
        fn prop(mut table: TestTable, target: Key<PeerId>) -> bool {
            let num_to_target = table.count_nodes_between(&target);
            let distance = table.local_key.distance(&target);
            let base2 = U256::from(2);
            let mut iter = ClosestBucketsIter::new(distance);
            iter.all(|i| {
                // Flip the distance bit related to the bucket.
                let d = Distance(distance.0 ^ (base2.pow(U256::from(i.get()))));
                let k = table.local_key.for_distance(d);
                if distance.0.bit(i.get()) {
                    // Bit flip `1` -> `0`, the key must be closer than `target`.
                    d < distance && table.count_nodes_between(&k) <= num_to_target
                } else {
                    // Bit flip `0` -> `1`, the key must be farther than `target`.
                    d > distance && table.count_nodes_between(&k) >= num_to_target
                }
            })
        }

        QuickCheck::new()
            .tests(10)
            .quickcheck(prop as fn(_, _) -> _)
    }
}
