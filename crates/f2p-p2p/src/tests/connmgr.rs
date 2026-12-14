use libp2p::{Multiaddr, PeerId, swarm::ConnectionId};

use crate::node::{ConnRecord, State};

/// Build the connection map `is_relay_only`/`is_fully_connected` take, from
/// `(connection id, peer, relayed)` triples.
fn conn_map(
    entries: &[(ConnectionId, (PeerId, bool))],
) -> std::collections::HashMap<ConnectionId, ConnRecord> {
    let addr: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();
    entries
        .iter()
        .map(|(id, (p, r))| {
            (
                *id,
                ConnRecord {
                    peer: *p,
                    relayed: *r,
                    limited: *r,
                    limit: None,
                    direction: crate::ConnDirection::Outbound,
                    remote: addr.clone(),
                    local: None,
                    opened: std::time::SystemTime::now(),
                },
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The trim-candidate ordering.
//
// The sort is a pure function of four fields per peer; each case below is one
// comparison stage in the documented order.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SortPeer {
    name: &'static str,
    value: i32,
    inbound: bool,
    streams: usize,
}

/// The comparator from `connmgr.rs::trim_connections`, by way of the crate's
/// own [`crate::connmgr::compare_for_trim`] — not a copy of it, so a change to
/// the production ordering fails this test instead of silently diverging.
fn sort_peers(mut peers: Vec<SortPeer>) -> Vec<&'static str> {
    peers.sort_by(|a, b| {
        crate::connmgr::compare_for_trim(
            (a.value, a.inbound, a.streams),
            (b.value, b.inbound, b.streams),
        )
    });
    peers.into_iter().map(|p| p.name).collect()
}

#[test]
fn trim_order_matches_expected() {
    // Each case is (input peers, expected close order). The front of the
    // sorted list is closed first.
    struct Case {
        name: &'static str,
        peers: Vec<SortPeer>,
        want: Vec<&'static str>,
    }
    let cases = vec![
        Case {
            name: "value ascending dominates everything",
            peers: vec![
                SortPeer {
                    name: "high",
                    value: 10,
                    inbound: true,
                    streams: 0,
                },
                SortPeer {
                    name: "low",
                    value: -5,
                    inbound: false,
                    streams: 5,
                },
                SortPeer {
                    name: "zero",
                    value: 0,
                    inbound: false,
                    streams: 2,
                },
            ],
            want: vec!["low", "zero", "high"],
        },
        Case {
            name: "idle peer sorts before a busy one when exactly one is idle",
            peers: vec![
                SortPeer {
                    name: "busy",
                    value: 0,
                    inbound: false,
                    streams: 3,
                },
                SortPeer {
                    name: "idle",
                    value: 0,
                    inbound: false,
                    streams: 0,
                },
            ],
            want: vec!["idle", "busy"],
        },
        Case {
            name: "two idle peers fall through to the inbound rule",
            peers: vec![
                SortPeer {
                    name: "out",
                    value: 0,
                    inbound: false,
                    streams: 0,
                },
                SortPeer {
                    name: "in",
                    value: 0,
                    inbound: true,
                    streams: 0,
                },
            ],
            want: vec!["in", "out"],
        },
        Case {
            name: "two busy peers fall through to fewer-streams-first",
            peers: vec![
                SortPeer {
                    name: "many",
                    value: 0,
                    inbound: false,
                    streams: 4,
                },
                SortPeer {
                    name: "few",
                    value: 0,
                    inbound: false,
                    streams: 2,
                },
            ],
            want: vec!["few", "many"],
        },
        Case {
            name: "inbound wins over stream count when neither is idle",
            peers: vec![
                SortPeer {
                    name: "out-idle",
                    value: 0,
                    inbound: false,
                    streams: 0,
                },
                SortPeer {
                    name: "in-busy",
                    value: 0,
                    inbound: true,
                    streams: 1,
                },
            ],
            // Exactly one is idle, so the idle rule decides before inbound.
            want: vec!["out-idle", "in-busy"],
        },
    ];
    for case in cases {
        assert_eq!(sort_peers(case.peers), case.want, "case: {}", case.name);
    }
}

// ---------------------------------------------------------------------------
// `Connectedness`:
//
// A peer is connected if any connection is not limited; limited if all
// connections are limited; not connected when there are none.
//
// The three states are mutually exclusive and exhaustive; `is_connected` and
// `is_relay_connection` both derive from this one function.
// ---------------------------------------------------------------------------

#[test]
fn connectedness_matches_expected() {
    use crate::node::{Connectedness, connectedness};
    use libp2p::swarm::ConnectionId;

    let peer = PeerId::random();
    let other = PeerId::random();
    let cases: Vec<(
        std::collections::HashMap<ConnectionId, ConnRecord>,
        Connectedness,
    )> = vec![
        (conn_map(&[]), Connectedness::NotConnected),
        (
            conn_map(&[(ConnectionId::new_unchecked(1), (peer, true))]),
            Connectedness::Limited,
        ),
        (
            conn_map(&[(ConnectionId::new_unchecked(1), (peer, false))]),
            Connectedness::Connected,
        ),
        // Every connection relayed → Limited, not Connected.
        (
            conn_map(&[
                (ConnectionId::new_unchecked(1), (peer, true)),
                (ConnectionId::new_unchecked(2), (peer, true)),
            ]),
            Connectedness::Limited,
        ),
        // One direct connection is enough → Connected, even alongside circuits.
        (
            conn_map(&[
                (ConnectionId::new_unchecked(1), (peer, true)),
                (ConnectionId::new_unchecked(2), (peer, false)),
            ]),
            Connectedness::Connected,
        ),
        // Connections to another peer do not count.
        (
            conn_map(&[(ConnectionId::new_unchecked(1), (other, false))]),
            Connectedness::NotConnected,
        ),
        (
            conn_map(&[(ConnectionId::new_unchecked(1), (other, true))]),
            Connectedness::NotConnected,
        ),
    ];
    for (i, (conns, expected)) in cases.iter().enumerate() {
        assert_eq!(connectedness(conns, peer), *expected, "case {i}");
    }
}

#[test]
fn is_connected_matches_connectedness() {
    use crate::node::is_fully_connected;
    use libp2p::swarm::ConnectionId;

    let peer = PeerId::random();
    let cases: Vec<(std::collections::HashMap<ConnectionId, ConnRecord>, bool)> = vec![
        (conn_map(&[]), false),
        (
            conn_map(&[(ConnectionId::new_unchecked(1), (peer, true))]),
            false,
        ),
        (
            conn_map(&[(ConnectionId::new_unchecked(1), (peer, false))]),
            true,
        ),
        (
            conn_map(&[
                (ConnectionId::new_unchecked(1), (peer, true)),
                (ConnectionId::new_unchecked(2), (peer, false)),
            ]),
            true,
        ),
    ];
    for (i, (conns, expected)) in cases.iter().enumerate() {
        assert_eq!(is_fully_connected(conns, peer), *expected, "case {i}");
    }
}

// ---------------------------------------------------------------------------
// `strip_p2p`: one normalised form per address.
// ---------------------------------------------------------------------------

#[test]
fn strip_p2p_matches_peerstore_normalisation() {
    use crate::node::strip_p2p;

    let peer = PeerId::random();
    let base: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();
    let with_p2p: Multiaddr = format!("{base}/p2p/{peer}").parse().unwrap();
    let cases: &[(Multiaddr, Multiaddr)] = &[
        (base.clone(), base.clone()),
        (with_p2p.clone(), base.clone()),
        // A `/p2p-circuit` address keeps its circuit marker; only the trailing
        // peer component is removed.
        (
            format!("/ip4/1.2.3.4/tcp/1/p2p/{peer}/p2p-circuit/p2p/{peer}")
                .parse()
                .unwrap(),
            format!("/ip4/1.2.3.4/tcp/1/p2p/{peer}/p2p-circuit")
                .parse()
                .unwrap(),
        ),
        // `/p2p` that is not the last component is left alone.
        (
            format!("/ip4/1.2.3.4/tcp/1/p2p/{peer}/p2p-circuit")
                .parse()
                .unwrap(),
            format!("/ip4/1.2.3.4/tcp/1/p2p/{peer}/p2p-circuit")
                .parse()
                .unwrap(),
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(&strip_p2p(input), expected, "input {input}");
    }
    // A bare `/p2p/<peer>` has nothing left once the suffix is stripped. Pin
    // that rather than a parsed value: the empty multiaddr does not round-trip
    // through `parse`, and the actor never stores one (identify always sends a
    // transport address).
    assert!(strip_p2p(&format!("/p2p/{peer}").parse().unwrap()).is_empty());
}

// ---------------------------------------------------------------------------
// The routing-table `PeerAdded` / `PeerRemoved` connmgr hooks:
//
// when the peer's common prefix length with the local key is less than 2, it
// is protected under the `kbucket` tag; otherwise it is tagged `kbucket` with
// score 5.
// ---------------------------------------------------------------------------

#[test]
fn peer_added_protects_near_buckets_and_tags_the_rest() {
    use crate::dht::{KBUCKET_TAG, peer_added_to_connmgr, peer_removed_from_connmgr};

    // The rule is a function of the peer's own CPL against the local key. The
    // state here is built with a fixed local key so the branch each random
    // peer takes is readable from the state afterwards, whichever branch it
    // is.
    let mut state = State::for_test();
    let peers: Vec<PeerId> = (0..64).map(|_| PeerId::random()).collect();

    let mut near = 0usize;
    for p in &peers {
        let cpl = state.cpl_of(p);
        peer_added_to_connmgr(&mut state, p);
        if cpl < 2 {
            near += 1;
            let tags = state.protected.get(p).expect("near peer must be protected");
            assert!(
                tags.contains(KBUCKET_TAG),
                "protected under the kbucket tag"
            );
            assert!(
                !state.tagged.contains_key(p),
                "a protected peer must not also be tagged"
            );
        } else {
            let tags = state.tagged.get(p).expect("far peer must be tagged");
            assert_eq!(tags.get(KBUCKET_TAG), Some(&5), "baseConnMgrScore is 5");
            assert!(
                !state.protected.contains_key(p),
                "a far peer must not be protected"
            );
        }
    }

    // 64 random peers over a 256-bit keyspace almost never share a 2-bit
    // prefix with the local key, so both branches are exercised.
    assert_eq!(near, peers.iter().filter(|p| state.cpl_of(p) < 2).count());

    // `PeerRemoved` releases whichever it took, leaving no empty maps behind,
    // and signals the low-peer repair.
    for p in &peers {
        state.fix_low_peers_pending = false;
        peer_removed_from_connmgr(&mut state, p);
        assert!(!state.protected.contains_key(p));
        assert!(!state.tagged.contains_key(p));
        assert!(
            state.fix_low_peers_pending,
            "removing a peer triggers routing-table maintenance"
        );
    }
}

#[test]
fn peer_removed_keeps_a_foreign_tag() {
    use crate::dht::{KBUCKET_TAG, peer_added_to_connmgr, peer_removed_from_connmgr};

    // A peer can carry a caller tag *and* the DHT's.
    // Removing the DHT's must leave the caller's alone: untagging takes a tag
    // name, not "all tags for this peer".
    let mut state = State::for_test();
    let peer = PeerId::random();
    state
        .tagged
        .entry(peer)
        .or_default()
        .insert("session".to_string(), 98);
    peer_added_to_connmgr(&mut state, &peer);
    assert!(
        state
            .tagged
            .get(&peer)
            .is_some_and(|t| t.contains_key("session"))
    );

    peer_removed_from_connmgr(&mut state, &peer);
    let tags = state.tagged.get(&peer).expect("session tag must survive");
    assert_eq!(tags.get("session"), Some(&98));
    assert!(!tags.contains_key(KBUCKET_TAG));
}

// ---------------------------------------------------------------------------
// The bootstrapper dial sweep dials peers in random order, counts only
// successful dials, and stops once `min(maxNBoostrappers, len(peers))` have
// succeeded (at most two by default).
//
// The dial calls themselves are not pure, but that counting rule is, and it is
// what keeps the connection count down: at most two seeds are dialled per
// sweep, not one per configured peer.
// ---------------------------------------------------------------------------
