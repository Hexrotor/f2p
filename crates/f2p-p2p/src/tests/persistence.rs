use libp2p::PeerId;

#[test]
fn seeding_stops_at_max_n_bootstrappers() {
    use crate::node::{MAX_N_BOOTSTRAPPERS, Seeding};

    assert_eq!(MAX_N_BOOTSTRAPPERS, 2, "expected bootstrap count");

    // Each case: configured seeds, then the sequence of dial outcomes. The
    // sweep must stop once `want = min(MAX_N_BOOTSTRAPPERS, len(seeds))`
    // connect, regardless of how many are left — and a list shorter than the
    // threshold never reports success at all, which is what sends the seed
    // phase on to the saved sweep.
    struct Case {
        seeds: usize,
        outcomes: Vec<bool>, // true = the dial connected
        want_tried: usize,
        want_reached: bool,
    }
    let cases = vec![
        Case {
            seeds: 0,
            outcomes: vec![],
            want_tried: 0,
            want_reached: false,
        },
        // One seed, one answer: `want == 1`, so this does report success.
        Case {
            seeds: 1,
            outcomes: vec![true],
            want_tried: 1,
            want_reached: true,
        },
        // Fewer seeds than the threshold: `want == len`, so only a clean
        // sweep of the whole list reports success.
        Case {
            seeds: 2,
            outcomes: vec![true, true],
            want_tried: 2,
            want_reached: true,
        },
        // The sweep stops at two successes and never reaches the third.
        Case {
            seeds: 3,
            outcomes: vec![true, true, true],
            want_tried: 2,
            want_reached: true,
        },
        // The bench's real five-entry list.
        Case {
            seeds: 5,
            outcomes: vec![true, true, true, true, true],
            want_tried: 2,
            want_reached: true,
        },
        // Failures do not count: the sweep walks the whole list.
        Case {
            seeds: 5,
            outcomes: vec![false; 5],
            want_tried: 5,
            want_reached: false,
        },
        // A failure then two successes: three dials, then stop.
        Case {
            seeds: 5,
            outcomes: vec![false, true, true, true, true],
            want_tried: 3,
            want_reached: true,
        },
        // A short list where one dial fails: `want == 2`, `found == 1`, so the
        // sweep reports false and the saved phase falls through.
        Case {
            seeds: 2,
            outcomes: vec![true, false],
            want_tried: 2,
            want_reached: false,
        },
    ];

    for case in cases {
        // The bootstrap dial's header.
        let mut s = Seeding::new();
        s.want = MAX_N_BOOTSTRAPPERS.min(case.seeds);
        s.queue
            .extend(std::iter::repeat_with(PeerId::random).take(case.seeds));
        let mut tried = 0usize;
        let mut reached = false;
        for &ok in &case.outcomes {
            if s.found == s.want && s.want > 0 || s.queue.is_empty() {
                break;
            }
            s.queue.pop();
            tried += 1;
            if ok {
                reached = s.bootstrap_connected();
                if reached {
                    break;
                }
            }
        }
        assert_eq!(
            tried, case.want_tried,
            "{} seeds, outcomes {:?}",
            case.seeds, case.outcomes
        );
        assert_eq!(
            reached, case.want_reached,
            "{} seeds, outcomes {:?}: `dialBootstrappers`' return value",
            case.seeds, case.outcomes
        );
    }
}

// ---------------------------------------------------------------------------
// Routing-table persistence.
//
// A table is worth saving when it holds at least
// `max(minRTRefreshThreshold, previous/2)` peers.
//
// The default persist interval is an hour, so this runs on every node; the
// two predicates below decide what gets saved and what a restore may dial.
// ---------------------------------------------------------------------------

#[test]
fn routing_table_snapshot_matches_expected() {
    use std::time::{Duration, SystemTime};

    use crate::dht::persistence::{
        PERSIST_INTERVAL, Snapshot, first_save_delay, restore_threshold, save, saved_seeds,
    };
    use libp2p::Multiaddr;

    assert_eq!(PERSIST_INTERVAL, Duration::from_secs(3600), "one hour");
    // The first save delay is capped at the persist interval.
    assert_eq!(
        first_save_delay(Duration::from_secs(600)),
        Duration::from_secs(600)
    );
    assert_eq!(
        first_save_delay(Duration::from_secs(7200)),
        PERSIST_INTERVAL
    );
    // `restore_threshold` is `max(alpha, MAX_N_BOOTSTRAPPERS)`.
    assert_eq!(restore_threshold(1), 2);
    assert_eq!(restore_threshold(10), 10);
    assert_eq!(restore_threshold(4), 4);

    let now = SystemTime::now();
    let addr: Multiaddr = "/ip4/192.0.2.1/tcp/4001".parse().unwrap();
    let circuit: Multiaddr =
        "/ip4/192.0.2.1/tcp/4001/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN/p2p-circuit"
            .parse()
            .unwrap();

    // Savable addresses exclude expiry-bound ones.
    let peers: Vec<PeerId> = (0..12).map(|_| PeerId::random()).collect();
    let mut peerstore = std::collections::HashMap::new();
    for p in &peers {
        peerstore.insert(*p, vec![addr.clone()]);
    }
    // The last peer only ever advertises a circuit address, which expires.
    peerstore.insert(peers[11], vec![circuit.clone()]);

    // The address-saving filter drops the expiry-bound address, so 11 of 12
    // survive — above `max(minRTRefreshThreshold, previous/2)` with no
    // previous.
    let connected = std::collections::HashMap::new();
    let snap = save(&peers, &peerstore, &connected, None, now).expect("11 peers is worth saving");
    assert_eq!(snap.peers.len(), 11, "circuit-only peer excluded");
    assert!(
        !snap.peers.iter().any(|(p, _)| *p == peers[11]),
        "a peer whose every address expires must not be saved"
    );

    // A table that shrank below `previous/2` keeps the previous snapshot
    // (11 < 40/2).
    let big = Snapshot {
        peers: vec![(peers[0], vec![addr.clone()]); 40],
        saved_at: now,
    };
    assert!(save(&peers, &peerstore, &connected, Some(&big), now).is_none());

    // A snapshot older than `maxBaselineAge` (15 days) stops being a baseline,
    // so the smaller table replaces it. It is dated explicitly rather than
    // subtracted from `now`, since the test must not depend on how far the
    // monotonic clock can be wound back.
    let old = Snapshot {
        peers: vec![(peers[0], vec![addr.clone()]); 40],
        saved_at: now - Duration::from_secs(16 * 24 * 3600),
    };
    assert!(save(&peers, &peerstore, &connected, Some(&old), now).is_some());

    // A snapshot dated in the future is not a baseline either.
    let future = Snapshot {
        peers: vec![(peers[0], vec![addr.clone()]); 40],
        saved_at: now + Duration::from_secs(60),
    };
    assert!(save(&peers, &peerstore, &connected, Some(&future), now).is_some());

    // `saved_seeds` excludes the bootstrap peers and keeps each peer's
    // snapshot addresses.
    let bootstrap: std::collections::HashSet<PeerId> = [peers[0]].into_iter().collect();
    let seeds = saved_seeds(Some(&snap), &bootstrap);
    assert_eq!(
        seeds.len(),
        10,
        "12 saved peers minus the bootstrap peer and the circuit-only one"
    );
    assert!(!seeds.iter().any(|s| s.peer_id == peers[0]));
    assert!(
        seeds.iter().all(|s| !s.addrs.is_empty()),
        "saved seeds carry the snapshot addresses"
    );
    let none: std::collections::HashSet<PeerId> = std::collections::HashSet::new();
    assert_eq!(saved_seeds(Some(&snap), &none).len(), 11);
    assert!(saved_seeds(None, &none).is_empty());
}

#[test]
fn snapshot_puts_the_connected_address_first() {
    use std::time::SystemTime;

    use crate::dht::persistence::{save, snapshot_peers};
    use libp2p::Multiaddr;

    // `snapshot_peers` builds the known-address list as the connected
    // addresses followed by the advertised ones, and `savableAddrs` keeps the
    // first `maxSavedAddrsPerPeer = 10`. The connected address is the one
    // known to work, so it must sit inside that window even when the
    // peerstore lists it last — otherwise a restore dials stale addresses
    // only.
    let peer = PeerId::random();
    let mut peerstore = std::collections::HashMap::new();
    let mut advertised = Vec::new();
    // Real addresses carry a transport component; a bare `/ip4/...` has none,
    // and the dialability check drops those before they reach the snapshot.
    for i in 0..10u16 {
        advertised.push(
            format!("/ip4/192.0.2.{i}/tcp/{}", 4001 + i)
                .parse::<Multiaddr>()
                .unwrap(),
        );
    }
    let connected_addr: Multiaddr = "/ip4/198.51.100.7/tcp/4001".parse().unwrap();
    // 10 advertised addresses already fill the cap, and the connected one is
    // listed 11th: without `connectedAddrs` it never reaches the snapshot.
    advertised.push(connected_addr.clone());
    peerstore.insert(peer, advertised.clone());

    let mut connected = std::collections::HashMap::new();
    connected.insert(peer, vec![connected_addr.clone()]);
    let peers = snapshot_peers(&[peer], &peerstore, &connected);
    assert_eq!(peers.len(), 1);
    assert_eq!(
        peers[0].1.len(),
        10,
        "maxSavedAddrsPerPeer still caps the list"
    );
    assert_eq!(
        peers[0].1[0], connected_addr,
        "the connected address is prepended"
    );

    // A connected address the peerstore does not advertise is not prepended:
    // the connected-address filter keeps only advertised addresses, so the
    // two lists never disagree.
    use crate::node::connected_addrs;
    let foreign: Multiaddr = "/ip4/203.0.113.9/tcp/4001".parse().unwrap();
    let mut conns = std::collections::HashMap::new();
    conns.insert(
        libp2p::swarm::ConnectionId::new_unchecked(1),
        crate::node::ConnRecord {
            peer,
            relayed: false,
            limited: false,
            limit: None,
            direction: crate::ConnDirection::Outbound,
            remote: foreign.clone(),
            local: None,
            opened: SystemTime::now(),
        },
    );
    let mut connected_only = std::collections::HashMap::new();
    connected_only.insert(peer, connected_addrs(&conns, peer, &advertised));
    assert!(
        connected_only[&peer].is_empty(),
        "a connection address the peerstore does not list is dropped"
    );
    let peers = snapshot_peers(&[peer], &peerstore, &connected_only);
    assert_eq!(peers[0].1.len(), 10);
    assert_ne!(peers[0].1[0], foreign);

    // A listed connection address is picked up by `connected_addrs` itself,
    // which is what the actor feeds `snapshot_peers`.
    let mut conns = std::collections::HashMap::new();
    conns.insert(
        libp2p::swarm::ConnectionId::new_unchecked(1),
        crate::node::ConnRecord {
            peer,
            relayed: false,
            limited: false,
            limit: None,
            direction: crate::ConnDirection::Outbound,
            remote: connected_addr.clone(),
            local: None,
            opened: SystemTime::now(),
        },
    );
    let mut connected = std::collections::HashMap::new();
    connected.insert(peer, connected_addrs(&conns, peer, &advertised));
    let peers = snapshot_peers(&[peer], &peerstore, &connected);
    assert_eq!(peers[0].1[0], connected_addr);

    // An empty connection map leaves only peerstore addresses. A single
    // peer is below the minimum table size for a snapshot.
    let empty = std::collections::HashMap::new();
    assert!(save(&[peer], &peerstore, &empty, None, SystemTime::now()).is_none());
    let table: Vec<PeerId> = (0..10).map(|_| PeerId::random()).collect();
    let mut store = std::collections::HashMap::new();
    for p in &table {
        store.insert(*p, vec![connected_addr.clone()]);
    }
    assert!(save(&table, &store, &empty, None, SystemTime::now()).is_some());
}

// ---------------------------------------------------------------------------
// The lookup-check verdict: a successful lookup that returned no peers is an
// error when the routing table is at least one bucket large; otherwise the
// lookup's own result is returned.
//
// The same rule gates `peer_found` admission and the `pingAndEvictPeers`
// liveness sweep, whose ping refresh function is the lookup check itself.
// ---------------------------------------------------------------------------
