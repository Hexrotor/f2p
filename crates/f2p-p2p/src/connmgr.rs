//! Connection manager.

use std::time::Duration;

use libp2p::{PeerId, Swarm};

use crate::{behaviour::Behaviour, node::State};

/// Connection-manager watermarks and the period gate.
///
/// Ordering is by *tag value*, ascending, not "tagged = protected":
/// candidates are sorted by value first and only then prefer idle and inbound
/// connections. Protection is a separate mechanism
/// (`ConnManager().Protect`). Treating any tag as protection would mean a peer
/// tagged with a *negative* value is never trimmed even though it should be
/// trimmed first.
pub(crate) struct ConnLimits {
    pub low: usize,
    pub high: usize,
    pub grace: Duration,
    /// At most one trim per period. Without it the 50 ms tick would start a
    /// trim on every tick while the node sits above the high watermark.
    pub silence: Duration,
}

/// Connection trimming for the configured watermarks.
///
/// Order of decisions:
///   0. either watermark being zero disables the manager.
///   1. `connCount <= low` → no-op. The count is **connections**, not peers:
///      one peer with three connections counts three.
///   2. build the candidate set from unprotected peers whose `firstSeen` is
///      outside the grace period; `ncandidates` accumulates their connection
///      counts.
///   3. `ncandidates < low` → trim nothing: connections that are merely young
///      are never killed.
///   4. sort by `compare_for_trim`.
///   5. take peers until `target = ncandidates - low` connections are selected,
///      and close **every connection** of each selected peer.
///
/// A relayed connection is a normal candidate here; the connection manager does
/// not special-case circuits, only `Protect` does. AutoRelay protects its
/// relays.
/// The comparator used by `trim_connections` with `sortByMoreStreams = false`.
///
/// The tuple is `(value, inbound, streams)`. Extraction keeps the sort in
/// `trim_connections` and this copy in the crate, so a test cannot drift from
/// the production ordering.
pub(crate) fn compare_for_trim(
    (a_val, a_in, a_streams): (i32, bool, usize),
    (b_val, b_in, b_streams): (i32, bool, usize),
) -> std::cmp::Ordering {
    a_val
        .cmp(&b_val)
        .then_with(|| {
            // "prefer closing inactive connections": an idle peer sorts
            // before a busy one when exactly one of them is idle.
            if a_streams != b_streams && (a_streams == 0 || b_streams == 0) {
                a_streams.cmp(&b_streams)
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| b_in.cmp(&a_in))
        .then_with(|| a_streams.cmp(&b_streams))
}

pub(crate) fn trim_connections(
    swarm: &mut Swarm<Behaviour>,
    state: &mut State,
    limits: &ConnLimits,
) {
    // A zero watermark means the manager is disabled. Without the guard a
    // `connection_manager(0, 0, ..)` would trim every connection down to zero.
    if limits.low == 0 || limits.high == 0 {
        return;
    }
    // The count is of live connections, tracked through the notifee. The swarm
    // exposes the same set as the sum of per-peer connection counts.
    let conn_count: usize = swarm
        .connected_peers()
        .map(|p| state.peer_conns.get(p).map_or(0, |c| c.len()))
        .sum();
    if conn_count <= limits.low {
        return;
    }

    let now = tokio::time::Instant::now();
    // `firstSeen` is per *peer*, set on the first `Connected` notification and
    // cleared when the peer's last connection goes away.
    //
    // `tokio::time::Instant` is monotonic from an arbitrary origin (system
    // uptime on Windows), so `now - grace` can underflow on a machine that
    // just booted. The intended semantics are "no peer is old enough": return
    // rather than skipping the whole grace check, which would trim connections
    // younger than the grace period.
    let Some(grace_start) = now.checked_sub(limits.grace) else {
        return;
    };
    let streams_now = state
        .stream_counts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut candidates: Vec<(PeerId, i32, bool, usize)> = Vec::new();
    let mut ncandidates = 0usize;
    for peer in swarm.connected_peers().copied().collect::<Vec<_>>() {
        if state.protected.contains_key(&peer) {
            continue;
        }
        let first_seen = state.connected_since.get(&peer).copied().unwrap_or(now);
        if first_seen > grace_start {
            continue;
        }
        let Some(conns) = state.peer_conns.get(&peer) else {
            continue;
        };
        if conns.is_empty() {
            continue;
        }
        let value: i32 = state
            .tagged
            .get(&peer)
            .map(|tags| tags.values().sum())
            .unwrap_or(0);
        let inbound = conns.iter().any(|(_, dir)| *dir);
        // Stream counts are summed over the peer's connections: the counts
        // are keyed by connection id, because each connection reports its own
        // total, so sum this peer's ids.
        let streams: usize = conns
            .iter()
            .map(|(id, _)| streams_now.get(id).copied().unwrap_or(0))
            .sum();
        candidates.push((peer, value, inbound, streams));
        ncandidates += conns.len();
    }

    if ncandidates < limits.low {
        return;
    }

    // `compare_for_trim` order:
    //   temp entries first (we create none — a peer exists only once connected),
    //   then ascending value,
    //   then peers with zero streams before peers with streams,
    //   then inbound before outbound,
    //   then fewer streams first (`sortByMoreStreams == false`).
    candidates.sort_by(|a, b| compare_for_trim((a.1, a.2, a.3), (b.1, b.2, b.3)));

    let mut target = ncandidates - limits.low;
    for (peer, _, _, _) in candidates {
        if target == 0 {
            break;
        }
        // Each selected peer has every connection closed, and the peer's
        // connection count is subtracted from the target.
        let ids: Vec<_> = state
            .peer_conns
            .get(&peer)
            .map(|c| c.iter().map(|(id, _)| *id).collect())
            .unwrap_or_default();
        let closed = ids.len();
        for id in ids {
            let _ = swarm.close_connection(id);
        }
        target = target.saturating_sub(closed);
        // Only the connections are closed here; the segment entry (and with it
        // `firstSeen`) is dropped by the `Disconnected` notification once the
        // peer's last connection is gone. The matching work happens in
        // `ConnectionClosed`.
    }
}
