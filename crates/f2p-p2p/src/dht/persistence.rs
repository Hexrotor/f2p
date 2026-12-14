//! Routing-table persistence.
//!
//! The routing table is saved on a fixed interval and an empty table is seeded
//! from the last snapshot after a restart. The default interval is **one
//! hour** — with the default in-memory datastore the snapshot lives as long as
//! the process does, which still covers the case that matters on a phone: the
//! swarm drops every connection (radio off, suspend) and the routing table
//! empties out.
//!
//! Two behaviours hang off the snapshot and are easy to miss:
//!
//! * The saved sweep takes a refresh hold while it dials the saved peers, and
//!   refresh requests are deferred while the hold is up. Without it the
//!   startup forced refresh runs against an empty table, fails with a lookup
//!   failure, and the restore's dials accomplish nothing.
//! * The hold is dropped as soon as the table reaches `restore_threshold`,
//!   which is `max(alpha, MAX_N_BOOTSTRAPPERS)` — not `MAX_N_BOOTSTRAPPERS`
//!   alone.
//!
//! What is *not* reproduced: the datastore. A persistent routing-table store
//! writes JSON under `/kad-dht/routing-table/<protocol>`, but a node with an
//! in-memory peerstore has nowhere durable to put it, and the node's public
//! API takes seed addresses rather than a datastore. The snapshot therefore
//! lives in `State`, which gives it the same lifetime an in-memory datastore
//! would.

use std::time::{Duration, SystemTime};

use libp2p::{Multiaddr, PeerId};

/// How often the routing table is saved: one hour.
pub(crate) const PERSIST_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// At most this many addresses are saved per peer.
const MAX_SAVED_ADDRS_PER_PEER: usize = 10;

/// A snapshot older than this stops being the baseline a new one is compared
/// against, so a table that settled smaller can replace it.
const MAX_BASELINE_AGE: Duration = Duration::from_secs(15 * 24 * 60 * 60);

/// The minimum table size used by `worth_saving`.
const MIN_RT_REFRESH_THRESHOLD: usize = 10;

/// One snapshot: the peers saved at `saved_at`.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    pub peers: Vec<(PeerId, Vec<Multiaddr>)>,
    pub saved_at: SystemTime,
}

/// Saving a table that shrank below half the previous snapshot would throw
/// away a better one.
fn worth_saving(peers: usize, previous: usize) -> bool {
    peers >= MIN_RT_REFRESH_THRESHOLD.max(previous / 2)
}

/// The previous snapshot's size, or 0 when it is missing or too old to count.
fn save_baseline(s: Option<&Snapshot>, now: SystemTime) -> usize {
    match s {
        None => 0,
        Some(s) => {
            // A snapshot dated in the future, because the clock was ahead
            // when it was saved, also stops counting.
            match now.duration_since(s.saved_at) {
                Ok(age) if age <= MAX_BASELINE_AGE => s.peers.len(),
                _ => 0,
            }
        }
    }
}

/// Circuit and certhash addresses are tied to a reservation or a certificate
/// and must not be persisted.
fn expires(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| {
        matches!(
            p,
            libp2p::multiaddr::Protocol::P2pCircuit | libp2p::multiaddr::Protocol::Certhash(_)
        )
    })
}

/// In order, the first `MAX_SAVED_ADDRS_PER_PEER` addresses that do not
/// expire **and** that the host can dial.
fn savable_addrs(addrs: &[Multiaddr]) -> Vec<Multiaddr> {
    let mut kept = Vec::with_capacity(addrs.len().min(MAX_SAVED_ADDRS_PER_PEER));
    for a in addrs {
        if kept.len() == MAX_SAVED_ADDRS_PER_PEER {
            break;
        }
        if !expires(a) && !kept.contains(a) && can_dial(a) {
            kept.push(a.clone());
        }
    }
    kept
}

/// Whether the host can dial an address, for the transports this crate
/// installs.
///
/// This crate's transports are TCP, QUIC v1 and the relay client
/// (`builder.rs:376-391`). There is no black-hole detector and no gater
/// installed, so only the transport, unspecified-address and IPv6 link-local
/// checks apply.
fn can_dial(addr: &Multiaddr) -> bool {
    let mut has_tcp = false;
    let mut has_quic_v1 = false;
    let mut has_circuit = false;
    for p in addr.iter() {
        match p {
            // TCP is one of the dialable transports.
            libp2p::multiaddr::Protocol::Tcp(_) => has_tcp = true,
            // QUIC must be **v1**; draft-29 is not dialable.
            libp2p::multiaddr::Protocol::QuicV1 => has_quic_v1 = true,
            // A relay-circuit address is dialable through the relay client.
            libp2p::multiaddr::Protocol::P2pCircuit => has_circuit = true,
            libp2p::multiaddr::Protocol::Udp(_) => {}
            libp2p::multiaddr::Protocol::WebRTCDirect
            | libp2p::multiaddr::Protocol::WebTransport
            | libp2p::multiaddr::Protocol::Ws(_)
            | libp2p::multiaddr::Protocol::Wss(_) => return false,
            _ => {}
        }
    }
    if !(has_tcp || has_quic_v1 || has_circuit) {
        return false;
    }
    // Unspecified addresses are not dialable.
    if is_ip_unspecified(addr) {
        return false;
    }
    // IPv6 link-local addresses are not dialable.
    if is_ip6_link_local(addr) {
        return false;
    }
    true
}

fn is_ip_unspecified(addr: &Multiaddr) -> bool {
    for p in addr.iter() {
        match p {
            libp2p::multiaddr::Protocol::Ip4(v4) => return v4.is_unspecified(),
            libp2p::multiaddr::Protocol::Ip6(v6) => return v6.is_unspecified(),
            _ => {}
        }
    }
    false
}

/// IPv6 link-local unicast is `fe80::/10`. Link-local multicast (`ff02::/16`)
/// is not checked: an address with a port never carries it.
fn is_ip6_link_local(addr: &Multiaddr) -> bool {
    for p in addr.iter() {
        if let libp2p::multiaddr::Protocol::Ip6(v6) = p {
            let seg = u16::from_be_bytes([v6.octets()[0], v6.octets()[1]]);
            return (seg & 0xffc0) == 0xfe80;
        }
    }
    false
}

/// Builds the snapshot to save.
///
/// The addresses currently connected, ahead of the rest of the peerstore's
/// list, then `savable_addrs` keeps the first `MAX_SAVED_ADDRS_PER_PEER`. The
/// cap is why the order matters — a connected address that the peerstore
/// lists late would otherwise be dropped from the snapshot.
///
/// `connected` holds `connected_addrs` for each peer (empty for a peer with no
/// live connection); a concurrent disagreement is handled the same way: a
/// connected address not in `advertised` is not prepended either.
pub(crate) fn snapshot_peers(
    table: &[PeerId],
    peerstore: &std::collections::HashMap<PeerId, Vec<Multiaddr>>,
    connected: &std::collections::HashMap<PeerId, Vec<Multiaddr>>,
) -> Vec<(PeerId, Vec<Multiaddr>)> {
    let mut peers = Vec::with_capacity(table.len());
    for p in table {
        let advertised = peerstore.get(p).cloned().unwrap_or_default();
        let mut known = connected.get(p).cloned().unwrap_or_default();
        known.extend(advertised);
        let addrs = savable_addrs(&known);
        if !addrs.is_empty() {
            peers.push((*p, addrs));
        }
    }
    peers
}

/// Builds the snapshot to store, or `None` when `worth_saving` says the
/// previous one is better. The datastore write happens outside this function.
pub(crate) fn save(
    table: &[PeerId],
    peerstore: &std::collections::HashMap<PeerId, Vec<Multiaddr>>,
    connected: &std::collections::HashMap<PeerId, Vec<Multiaddr>>,
    previous: Option<&Snapshot>,
    now: SystemTime,
) -> Option<Snapshot> {
    let baseline = save_baseline(previous, now);
    let peers = snapshot_peers(table, peerstore, connected);
    if !worth_saving(peers.len(), baseline) {
        return None;
    }
    Some(Snapshot {
        peers,
        saved_at: now,
    })
}

/// The delay before the first save: `min(refresh_interval, PERSIST_INTERVAL)`,
/// not the full hour. A node that crashes early still leaves a snapshot.
pub(crate) fn first_save_delay(refresh_interval: Duration) -> Duration {
    refresh_interval.min(PERSIST_INTERVAL)
}

/// The saved peers in random order, with the bootstrap peers excluded — they
/// are dialled in their own step, before the saved sweep.
///
/// Each entry keeps the addresses recorded in the snapshot: seeding dials
/// those addresses directly, so a peer whose address the peerstore no longer
/// holds is still reachable on restore.
pub(crate) fn saved_seeds(
    snapshot: Option<&Snapshot>,
    bootstrap: &std::collections::HashSet<PeerId>,
) -> Vec<crate::peer_info::PeerInfo> {
    let Some(s) = snapshot else {
        return Vec::new();
    };
    let mut seeds: Vec<crate::peer_info::PeerInfo> = s
        .peers
        .iter()
        .filter(|(p, _)| !bootstrap.contains(p))
        .map(|(p, addrs)| crate::peer_info::PeerInfo::new(*p, addrs.clone()))
        .collect();
    use rand::seq::SliceRandom;
    seeds.shuffle(&mut rand::rng());
    seeds
}

/// `max(alpha, MAX_N_BOOTSTRAPPERS)`. It is both "how many saved peers must
/// answer to do without the bootstrap peers" and "the table size at which a
/// held refresh may start".
pub(crate) fn restore_threshold(alpha: usize) -> usize {
    alpha.max(crate::node::MAX_N_BOOTSTRAPPERS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().expect("valid multiaddr")
    }

    // An address is kept only when `can_dial` accepts it.
    #[test]
    fn can_dial_matches_expected_transport_rules() {
        // The transports this crate installs (`builder.rs:376-391`).
        assert!(can_dial(&ma("/ip4/203.0.113.7/tcp/4001")));
        assert!(can_dial(&ma("/ip4/203.0.113.7/udp/4001/quic-v1")));
        assert!(can_dial(&ma("/dns4/example.com/tcp/4001")));
        assert!(can_dial(&ma(
            "/ip4/198.51.100.1/tcp/4001/p2p/12D3KooWBt8r1emwzEvmvGvtd4vp3nTGBG23eCjr8MoqVASLRNbV/p2p-circuit"
        )));
        // A bare IP has no transport.
        assert!(!can_dial(&ma("/ip4/203.0.113.7")));
        // QUIC draft-29 is not dialable.
        assert!(!can_dial(&ma("/ip4/203.0.113.7/udp/4001/quic")));
        // Transports this crate does not install.
        assert!(!can_dial(&ma("/ip4/203.0.113.7/tcp/4001/ws")));
        assert!(!can_dial(&ma("/ip4/203.0.113.7/udp/4001/webrtc-direct")));
        // Unspecified addresses.
        assert!(!can_dial(&ma("/ip4/0.0.0.0/tcp/4001")));
        assert!(!can_dial(&ma("/ip6/::/tcp/4001")));
        // IPv6 link-local.
        assert!(!can_dial(&ma("/ip6/fe80::1/tcp/4001")));
        assert!(can_dial(&ma("/ip6/2001:db8::1/tcp/4001")));
    }

    // The cap is applied **after** filtering, so an undialable address must not
    // displace a dialable one.
    #[test]
    fn savable_addrs_filters_before_capping() {
        let mut addrs = Vec::new();
        for i in 0..12u16 {
            addrs.push(ma(&format!("/ip4/192.0.2.{i}/tcp/{}", 4001 + i)));
        }
        // Ten undialable entries ahead of the dialable ones: they must be
        // dropped, not consume the budget.
        let mut leading = vec![ma("/ip4/192.0.2.200"), ma("/ip6/fe80::1/tcp/1")];
        leading.extend(addrs.clone());
        let kept = savable_addrs(&leading);
        assert_eq!(kept.len(), MAX_SAVED_ADDRS_PER_PEER);
        assert_eq!(kept[0], addrs[0]);
        assert!(kept.iter().all(can_dial));
        // Expiring addresses are still excluded first.
        let with_circuit = vec![
            ma(
                "/ip4/198.51.100.1/tcp/4001/p2p/12D3KooWBt8r1emwzEvmvGvtd4vp3nTGBG23eCjr8MoqVASLRNbV/p2p-circuit",
            ),
            addrs[0].clone(),
        ];
        assert_eq!(savable_addrs(&with_circuit), vec![addrs[0].clone()]);
    }
}
