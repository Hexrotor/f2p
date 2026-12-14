//! `find_peer`: resolving a peer id to a `PeerInfo`.
//!
//! A result is returned in exactly two cases:
//!
//! 1. The target has valid connectedness — `Connected` or `Limited` — checked
//!    once by the local lookup up front and again after the lookup.
//! 2. The target was dialled during the query: it is in the lookup result set
//!    and was queried or is still waiting for an answer.
//!
//! An unreachable state can never decide this: the result set `peers` is the k
//! closest peers in the heard, waiting and queried states, which never
//! contains an unreachable peer, so an unreachable-state comparison cannot be
//! true. A **heard-only** target — one that was never queried — is not a find
//! either; that case needs the lookup results to include heard-but-unanswered
//! peers, which the vendored `libp2p-kad` provides.

use std::time::Duration;

use libp2p::PeerId;

use crate::{
    dht::query,
    error::{Error, Result},
    node_handle::Node,
    peer_info::PeerInfo,
};

pub async fn find_peer(node: &Node, target: PeerId, timeout: Duration) -> Result<PeerInfo> {
    // No `id == self` shortcut: the local lookup reports `NotConnected` for
    // the local peer, so looking up self ends in `ErrNotFound`. Do not invent
    // a success path for it.
    if node.peer_id() == target {
        return Err(Error::NotFound);
    }

    // The local lookup checks the peer id, not the address list: success is
    // returned with an empty address list when the peerstore holds none.
    if let Some(local) = query::find_local(node, target).await? {
        return Ok(local);
    }

    let key = target.to_bytes();
    // The iterative phase and the follow-up share one deadline: whatever the
    // iterative phase used is gone. A separate `timeout / 2` here would
    // instead give the caller 1.5× the deadline it asked for, and could still
    // cut the follow-up short when the iterative phase finished early.
    let deadline = tokio::time::Instant::now() + timeout;
    // The lookup returns the peerset even when the deadline expires; the
    // partial set is still scanned for the target. The actor reproduces that
    // by finishing the query on deadline and reporting what it heard, so a
    // `Timeout` here means there is genuinely nothing to work with.
    let (peers, queried, waiting) = match query::run_query(node, key, target, timeout).await {
        Ok(out) => (out.peers, out.queried, out.waiting),
        // A deadline returns whatever the peerset held when it expired, and
        // the partial set is scanned — a deadline is never reported as an
        // error. The actor normally delivers that partial set (the deadline
        // simply ends the query), so this arm only covers the case where no
        // final event arrived at all, which is treated as an empty peerset.
        Err(Error::Timeout) => (Vec::new(), Vec::new(), Vec::new()),
        // A lookup failure is propagated rather than turned into a
        // not-found result.
        Err(e) => return Err(e),
    };

    // The target must have been queried or still be waiting for an answer at
    // the end of the iterative phase. A peer that was merely heard about — one
    // another peer told us exists — is not a find: we never talked to it, and
    // if we dial it now and it does not answer, it still ends in `ErrNotFound`.
    //
    // The scan is over the k closest **non-unreachable** peers, not over the
    // whole peerset: `peers` here is that same set, so a peer pushed out of
    // the top k by closer answers is not a find even if it was queried at
    // some point. Restricting to this set is what makes `waiting` (collected
    // over the whole peerset) consistent with that rule.
    //
    // The follow-up below dials the heard peers anyway, a connection-building
    // side effect; it changes the answer only by bringing the target up to
    // valid connectedness, which is checked by connectivity, not by
    // membership.
    let dialed = dialed_during_query(&peers, &queried, &waiting, target);

    // The follow-up queries only the heard/waiting peers — those that did not
    // answer. `follow_up` filters by `queried`, which is exactly the queried
    // set, so what it dials is the set that still needs a query.
    //
    // It is skipped entirely once the lookup is externally stopped: when the
    // deadline passed or the stop predicate fires, the lookup ends without a
    // follow-up. For `find_peer` the stop predicate is valid connectedness of
    // the target. Note this is keyed on connectivity alone, **not** on whether
    // the target was already queried: the follow-up runs for the heard peers
    // regardless, and one of those dials may be the target itself (a target
    // that was only heard is precisely the case the follow-up exists to
    // resolve).
    let mut connected = node.connected_peers().await?.contains(&target);
    if !connected {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        query::follow_up(node, &peers, &queried, remaining, Some(target)).await;
        connected = node.connected_peers().await?.contains(&target);
    }

    if dialed || connected {
        // The result is returned unconditionally here, even when the
        // peerstore holds no addresses for the peer.
        let addrs = node.peer_addrs(target).await?;
        return Ok(PeerInfo::new(target, addrs));
    }

    Err(Error::NotFound)
}

/// Whether the target was dialled during the iterative phase.
///
/// The target must be in the lookup result set — the k closest non-unreachable
/// peers — **and** be in `queried` or `waiting` at the end of the iterative
/// phase. A target that was only heard is not a find: we never talked to it.
///
/// An unreachable-state arm cannot fire: the lookup result set is the k
/// closest peers in states `Heard`, `Waiting` and `Queried`, which excludes
/// unreachable peers.
fn dialed_during_query(
    peers: &[PeerInfo],
    queried: &[PeerId],
    waiting: &[PeerId],
    target: PeerId,
) -> bool {
    peers.iter().any(|p| p.peer_id == target)
        && (queried.contains(&target) || waiting.contains(&target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acceptance_matches_routing_rules() {
        let target = PeerId::random();
        let other = PeerId::random();
        let set = |p: PeerId| vec![PeerInfo::new(p, Vec::new())];

        // (peers contain target, in queried, in waiting, expected)
        let cases: &[(bool, bool, bool, bool, &str)] = &[
            (true, true, false, true, "queried target is a find"),
            (true, false, true, true, "waiting target is a find"),
            (true, true, true, true, "queried and waiting"),
            (true, false, false, false, "heard-only target is not a find"),
            (false, true, false, false, "out of the top-k is not a find"),
            (false, false, true, false, "out of the top-k, waiting"),
            (false, false, false, false, "never heard"),
        ];

        for &(in_peers, in_queried, in_waiting, expected, why) in cases {
            let peers = if in_peers { set(target) } else { set(other) };
            let queried = if in_queried { vec![target] } else { Vec::new() };
            let waiting = if in_waiting { vec![target] } else { Vec::new() };
            assert_eq!(
                dialed_during_query(&peers, &queried, &waiting, target),
                expected,
                "{why}"
            );
        }
    }

    #[test]
    fn acceptance_ignores_other_peers() {
        let target = PeerId::random();
        let other = PeerId::random();
        assert!(!dialed_during_query(
            &[PeerInfo::new(other, Vec::new())],
            &[other],
            &[other],
            target,
        ));
    }
}
