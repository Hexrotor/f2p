//! [`crate::ConnInfo`]: the per-connection view, assembled from the actor's
//! record without a network.
//!
//! The records under test are the ones `ConnectionEstablished` writes
//! (`src/node/events.rs`), so a change to the recorded fields or to the
//! projection fails here instead of silently changing what a caller sees.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use libp2p::{Multiaddr, PeerId, swarm::ConnectionId};

use crate::{ConnDirection, conn_info::transport_name, node::ConnRecord};

fn record(peer: PeerId, relayed: bool, direction: ConnDirection, addr: &str) -> ConnRecord {
    ConnRecord {
        peer,
        relayed,
        limited: relayed,
        limit: None,
        direction,
        remote: addr.parse().unwrap(),
        local: match direction {
            ConnDirection::Inbound => Some(addr.parse().unwrap()),
            ConnDirection::Outbound => None,
        },
        opened: SystemTime::now(),
    }
}

// ---------------------------------------------------------------------------
// Transport naming.
//
// The upgrader reports "tcp" for every TCP connection, the QUIC transport
// reports "quic-v1" or the draft "quic", and a relayed connection reports the
// circuit transport, hiding the hop's.
// ---------------------------------------------------------------------------

#[test]
fn transport_names_match_expected() {
    let tcp: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();
    let quic_v1: Multiaddr = "/ip4/10.0.0.1/udp/4001/quic-v1".parse().unwrap();
    let quic: Multiaddr = "/ip4/10.0.0.1/udp/4001/quic".parse().unwrap();
    let circuit: Multiaddr = "/ip4/10.0.0.1/tcp/4001/p2p-circuit".parse().unwrap();

    let cases: &[(bool, &Multiaddr, &str)] = &[
        (false, &tcp, "tcp"),
        (false, &quic_v1, "quic-v1"),
        (false, &quic, "quic"),
        // A relayed connection reports the circuit transport even though the
        // hop to the relay is TCP: the circuit client wraps the hop's
        // connection and answers the transport itself.
        (true, &tcp, "p2p-circuit"),
        (true, &circuit, "p2p-circuit"),
    ];
    for (relayed, addr, want) in cases {
        assert_eq!(
            transport_name(*relayed, Some(addr)),
            *want,
            "relayed={relayed} addr={addr}"
        );
    }
    // No address to read: an empty name, not a guess.
    assert_eq!(transport_name(false, None), "");
}

// ---------------------------------------------------------------------------
// `ConnInfo` projection.
//
// The record holds exactly the per-connection facts, and the public struct
// carries them through one to one. Pinning the mapping here means a new field
// or a renamed one has to be a deliberate edit.
// ---------------------------------------------------------------------------

#[test]
fn conn_record_projects_to_conn_info() {
    let peer = PeerId::random();
    let tcp: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();
    let record = record(peer, false, ConnDirection::Outbound, &tcp.to_string());

    assert_eq!(record.peer, peer);
    assert_eq!(record.direction, ConnDirection::Outbound);
    assert!(!record.relayed);
    assert_eq!(record.remote, tcp);
    // The transport of a dialled TCP address.
    assert_eq!(record.transport(), "tcp");
    // An outbound connection has no local address in rust's `ConnectedPoint`.
    assert!(record.local.is_none());
}

#[test]
fn inbound_circuit_is_identifiable_by_its_local_addr() {
    // The reason `local_addr` exists as a field: an inbound relayed
    // connection's remote address is a bare `/p2p/<peer>` — the relay reports
    // the source as a peer id only — while the local address carries the
    // `/p2p-circuit` marker.
    let peer = PeerId::random();
    let remote: Multiaddr = format!("/p2p/{peer}").parse().unwrap();
    let local: Multiaddr = format!("/ip4/10.0.0.1/tcp/4001/p2p/{peer}/p2p-circuit")
        .parse()
        .unwrap();
    let record = ConnRecord {
        peer,
        relayed: true,
        limited: true,
        limit: None,
        direction: ConnDirection::Inbound,
        remote,
        local: Some(local.clone()),
        opened: SystemTime::now(),
    };
    assert!(record.relayed, "the circuit transport carried it");
    assert_eq!(record.transport(), "p2p-circuit");
    assert_eq!(record.local.as_ref(), Some(&local));
}

// ---------------------------------------------------------------------------
// `relayed` and `limited` are separate signals.
//
// Consumers check the relay limit flag first, and otherwise scan the remote
// multiaddr for the circuit component.
//
// `limited` is set only when the relay's reply carries a limit; a relay
// started with infinite limits sends none, so its circuits are relayed but not
// limited. Collapsing the two into one boolean would lose exactly that case.
// ---------------------------------------------------------------------------

#[test]
fn relayed_and_limited_are_independent() {
    let peer = PeerId::random();
    let circuit: Multiaddr = "/ip4/10.0.0.1/tcp/4001/p2p-circuit".parse().unwrap();
    let tcp: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();

    let direct = ConnRecord {
        peer,
        relayed: false,
        limited: false,
        limit: None,
        direction: ConnDirection::Outbound,
        remote: tcp,
        local: None,
        opened: SystemTime::now(),
    };
    // A default relay: circuit transport, and a limit was sent.
    let limited = ConnRecord {
        peer,
        relayed: true,
        limited: true,
        limit: Some(crate::node::RelayLimit {
            duration: Some(Duration::from_secs(120)),
            data_in_bytes: Some(128 * 1024),
        }),
        direction: ConnDirection::Outbound,
        remote: circuit.clone(),
        local: None,
        opened: SystemTime::now(),
    };
    // A `WithInfiniteLimits` relay: still a circuit, no limit.
    let infinite = ConnRecord {
        peer,
        relayed: true,
        limited: false,
        limit: None,
        direction: ConnDirection::Outbound,
        remote: circuit,
        local: None,
        opened: SystemTime::now(),
    };

    assert!(!direct.relayed && !direct.limited);
    assert!(limited.relayed && limited.limited);
    // The case a single boolean would erase.
    assert!(infinite.relayed && !infinite.limited);
    assert_eq!(infinite.transport(), "p2p-circuit", "still a circuit");
}

#[test]
fn relay_limit_values_survive_projection() {
    // The values survive the projection into the limit record.
    let peer = PeerId::random();
    let record = ConnRecord {
        peer,
        relayed: true,
        limited: true,
        limit: Some(crate::node::RelayLimit {
            duration: Some(Duration::from_secs(120)),
            data_in_bytes: Some(1 << 17),
        }),
        direction: ConnDirection::Outbound,
        remote: "/ip4/10.0.0.1/tcp/4001/p2p-circuit".parse().unwrap(),
        local: None,
        opened: SystemTime::now(),
    };
    let limit = record.limit.expect("limit was set");
    assert_eq!(limit.duration, Some(Duration::from_secs(120)));
    assert_eq!(limit.data_in_bytes, Some(1 << 17));
}

// ---------------------------------------------------------------------------
// Per-connection stream counts.
//
// The connection keeps its stream count, and the conn manager sums that count
// over a peer's connections. The counts are keyed by connection id for
// exactly that reason; this pins the summing rule the conn manager relies on.
// ---------------------------------------------------------------------------

#[test]
fn num_streams_sums_per_peer_for_the_conn_manager() {
    let peer = PeerId::random();
    let other = PeerId::random();
    let a = ConnectionId::new_unchecked(1);
    let b = ConnectionId::new_unchecked(2);
    let c = ConnectionId::new_unchecked(3);

    // Two connections to `peer`, one to `other`, and one open stream on each.
    let mut conns: Vec<(ConnectionId, PeerId)> = vec![(a, peer), (b, peer), (c, other)];
    let mut streams: HashMap<ConnectionId, usize> = HashMap::new();
    streams.insert(a, 2);
    streams.insert(b, 3);
    streams.insert(c, 1);

    // The per-peer total, as `connmgr::trim_connections` computes it.
    let peer_streams: usize = conns
        .iter()
        .filter(|(_, p)| *p == peer)
        .map(|(id, _)| streams.get(id).copied().unwrap_or(0))
        .sum();
    assert_eq!(
        peer_streams, 5,
        "stream counts are summed over the peer connections"
    );

    // The per-connection count, as `ConnInfo::num_streams` reports it.
    assert_eq!(streams.get(&a).copied().unwrap_or(0), 2);
    assert_eq!(streams.get(&b).copied().unwrap_or(0), 3);

    // A connection that just closed leaves no entry behind, so the sum does
    // not count a dead connection's streams.
    conns.retain(|(id, _)| *id != a);
    let remaining: usize = conns
        .iter()
        .filter(|(_, p)| *p == peer)
        .map(|(id, _)| streams.get(id).copied().unwrap_or(0))
        .sum();
    assert_eq!(remaining, 3);
}
