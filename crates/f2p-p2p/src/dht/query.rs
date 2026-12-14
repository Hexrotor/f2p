//! Helpers shared by DHT operations.

use std::time::Duration;

use libp2p::PeerId;

use crate::{command::LookupOutcome, error::Result, node_handle::Node, peer_info::PeerInfo};

/// Resolves a peer through the local peerstore when it is connected.
///
/// The peerstore result is returned as-is — including an empty address list —
/// because success is keyed on the peer id, not on the address list.
/// rust-libp2p has no public `Connectedness()`, so an open connection is used
/// as the `Connected` signal. Returns `Some` iff the peer is connected.
pub async fn find_local(node: &Node, peer: PeerId) -> Result<Option<PeerInfo>> {
    if node.connected_peers().await?.contains(&peer) {
        let addrs = node.peer_addrs(peer).await?;
        Ok(Some(PeerInfo::new(peer, addrs)))
    } else {
        Ok(None)
    }
}

/// One round of the iterative closest-peers lookup.
///
/// Returns a [`LookupOutcome`]: the k closest peers in the heard, waiting and
/// queried states, plus the `queried` and `waiting` lists that the caller's
/// acceptance rule distinguishes.
///
/// The iterative phase terminates once the β closest live peers have answered,
/// which is far earlier than rust-libp2p's stock "wait for k successful
/// responses". The vendored `libp2p-kad` carries that change already; this
/// crate only adds the follow-up phase below.
///
/// A timeout does **not** fail the lookup: the query returns whatever the
/// peerset holds so far, and the caller still scans it for the target. The
/// actor delivers the same partial set and flags it through
/// [`LookupOutcome::deadline_hit`], so a deadline here is not an error. The
/// one error that does come out is `Error::LookupFailure`, for a table with no
/// seed at all.
pub async fn run_query(
    node: &Node,
    key: Vec<u8>,
    target: PeerId,
    timeout: Duration,
) -> Result<LookupOutcome> {
    // The caller's stop condition is connectivity of the target, so the query
    // ends the moment the target is connected instead of finishing its normal
    // β termination.
    //
    // The caller's `timeout` is handed to the actor, not enforced here with
    // `tokio::time::timeout`. The lookup is bounded by the caller's deadline
    // and still returns the partial peerset on expiry; an outer timeout here
    // would instead drop the actor's later partial reply and report `Timeout`
    // for a lookup that actually had usable answers.
    node.get_closest_peers_until(key, target, timeout).await
}

/// The follow-up phase.
///
/// After the iterative lookup finishes, the query function runs again against
/// every peer that was **heard about but never successfully queried** — the
/// heard and waiting peers only. The result of that second request is
/// discarded; what matters is that the peer is dialled and asked, which
/// establishes the connection the caller's stop condition then observes.
///
/// Three things here differ from the stock dial helper:
///
/// - **The caller's remaining budget is the dial budget.** The follow-up
///   inherits the caller's deadline, so a dial may take whatever is left of
///   it. [`Node::connect`] would cut every dial at `dial_timeout` (5 s by
///   default), which is shorter than a cold relay/NAT dial and makes a lookup
///   fail that would otherwise complete.
/// - **Every heard peer is dialled, including one with no address in the
///   lookup result.** Dials go through the peerstore, which holds addresses
///   the lookup never saw; [`Node::connect_with_deadline`] applies the same
///   fallback.
/// - **Completion of one dial re-checks the stop condition**; the moment the
///   target is connected the remaining dials are cancelled.
pub async fn follow_up(
    node: &Node,
    heard: &[PeerInfo],
    queried: &[PeerId],
    timeout: Duration,
    stop_peer: Option<PeerId>,
) {
    let targets: Vec<&PeerInfo> = heard
        .iter()
        .filter(|p| p.peer_id != node.peer_id())
        .filter(|p| !queried.contains(&p.peer_id))
        .collect();

    if targets.is_empty() {
        return;
    }

    let target_count = targets.len();
    let t0 = tokio::time::Instant::now();
    tracing::debug!(
        targets = target_count,
        budget_ms = timeout.as_secs_f64() * 1000.0,
        "follow-up starting"
    );

    let deadline = tokio::time::Instant::now() + timeout;
    let mut futs: futures::stream::FuturesUnordered<_> = targets
        .into_iter()
        .map(|info| async move {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let r = node.connect_with_deadline(info, remaining).await;
            (info.peer_id, r)
        })
        .collect();

    // The stop condition is connectivity to the target; the caller checks it
    // after the wait too, so stopping early only avoids dials that would also
    // have been cancelled.
    use futures::StreamExt;
    let mut ok = 0usize;
    let mut fail = 0usize;
    while let Some((peer, r)) = futs.next().await {
        match r {
            Ok(()) => {
                ok += 1;
                tracing::debug!(
                    peer = %crate::short_peer_id(&peer),
                    elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
                    "follow-up dial ok"
                );
            }
            Err(e) => {
                fail += 1;
                tracing::debug!(
                    peer = %crate::short_peer_id(&peer),
                    err = %e,
                    elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
                    "follow-up dial failed"
                );
            }
        }
        // The stop condition is re-checked after every completed follow-up
        // and the rest are cancelled the moment it holds. Here it is
        // connectivity to the target, so once it is up the remaining dials are
        // pointless — and waiting for them is what makes a lookup linger after
        // it already has its answer.
        if let Some(target) = stop_peer
            && node.is_connected(target).await.unwrap_or(false)
        {
            tracing::debug!(
                target_elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0,
                "follow-up stopped: target connected"
            );
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }
    tracing::debug!(
        ok,
        fail,
        total_ms = t0.elapsed().as_secs_f64() * 1000.0,
        "follow-up finished"
    );
}
