use super::*;

// The boot delay applies only while the finder holds no relays. Once one is
// held, a single candidate is enough at any time — including immediately after
// construction.
#[test]
fn boot_delay_only_gates_the_first_relay() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);

    // No candidates at all: never ready.
    assert!(!relay.ready_to_reserve(now));

    // Below minCandidates, inside the boot delay: not ready.
    relay.candidates.insert(
        PeerId::random(),
        Candidate {
            added: now,
            addrs: Vec::new(),
            expires_at: None,
        },
    );
    assert!(!relay.ready_to_reserve(now));
    assert!(!relay.ready_to_reserve(now + Duration::from_secs(179)));

    // Still below minCandidates but the boot delay expired: ready.
    assert!(relay.ready_to_reserve(now + Duration::from_secs(180)));
}

// With a relay already held, `relays.len() > 0` skips the delay branch
// entirely.
#[test]
fn a_held_relay_bypasses_the_delay() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    relay.relays.insert(PeerId::random(), ());
    relay.candidates.insert(
        PeerId::random(),
        Candidate {
            added: now,
            addrs: Vec::new(),
            expires_at: None,
        },
    );
    assert!(
        relay.ready_to_reserve(now),
        "no waiting after the first relay"
    );
}

// Pruning drops anything older than `max_candidate_age`, and re-arms its clock
// to the earliest remaining expiry rather than to `now + age`.
#[test]
fn old_candidates_expire_at_max_candidate_age() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let (fresh, old) = (PeerId::random(), PeerId::random());
    relay.candidates.insert(
        old,
        Candidate {
            added: now,
            addrs: Vec::new(),
            expires_at: None,
        },
    );
    relay.candidates.insert(
        fresh,
        Candidate {
            added: now + Duration::from_secs(60),
            addrs: Vec::new(),
            expires_at: None,
        },
    );

    // Before the first entry ages out nothing is dropped.
    relay.prune(now + Duration::from_secs(1799));
    assert_eq!(relay.candidates.len(), 2);

    // At 30:00 the first entry goes, the second stays.
    relay.prune(now + Duration::from_secs(1800));
    assert_eq!(relay.candidates.len(), 1);
    assert!(relay.candidates.contains_key(&fresh));
    assert_eq!(
        relay.next_old_candidate_check,
        now + Duration::from_secs(60) + relay.config.max_candidate_age,
        "clock re-arms to the earliest remaining expiry"
    );
}

// Backoff pruning has the same shape, and a rejected peer is both removed from
// the candidates and put on backoff.
#[test]
fn reject_puts_the_candidate_on_backoff_until_it_expires() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let peer = PeerId::random();
    relay.candidates.insert(
        peer,
        Candidate {
            added: now,
            addrs: Vec::new(),
            expires_at: None,
        },
    );

    relay.reject_relay(peer, now);
    assert!(!relay.candidates.contains_key(&peer));
    assert!(relay.backoff.contains_key(&peer));

    // Backoff is one hour by default.
    relay.prune(now + Duration::from_secs(3599));
    assert!(relay.backoff.contains_key(&peer));
    relay.prune(now + Duration::from_secs(3600));
    assert!(!relay.backoff.contains_key(&peer));
}

#[test]
fn seed_peers_are_offered_before_a_lookup_and_respect_backoff() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let seed = PeerId::random();
    let addr: Multiaddr = "/ip4/127.0.0.1/tcp/1".parse().unwrap();
    relay.add_seed(seed, vec![addr]);

    assert!(relay.offer_seeds(now));
    assert!(relay.candidates.contains_key(&seed));
    assert!(!relay.offer_seeds(now), "a candidate is offered only once");

    relay.reject_relay(seed, now);
    assert!(!relay.offer_seeds(now), "backed-off seeds are skipped");

    let later = now + Duration::from_secs(3601);
    relay.prune(later);
    assert!(relay.offer_seeds(later));
    assert!(relay.candidates.contains_key(&seed));
}

#[test]
fn seed_addresses_lose_their_peer_component() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let seed = PeerId::random();
    let direct: Multiaddr = "/ip4/127.0.0.1/tcp/9".parse().unwrap();
    let with_peer: Multiaddr = format!("{direct}/p2p/{seed}").parse().unwrap();
    assert!(relay.add_seed(seed, vec![with_peer]));
    assert!(relay.offer_seeds(now));
    assert_eq!(relay.candidates[&seed].addrs, vec![direct]);
}

#[test]
fn seeds_with_only_circuit_addresses_are_ignored() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let seed = PeerId::random();
    let circuit: Multiaddr = format!("/ip4/127.0.0.1/tcp/1/p2p/{seed}/p2p-circuit")
        .parse()
        .unwrap();
    let direct: Multiaddr = "/ip4/127.0.0.1/tcp/2".parse().unwrap();
    relay.add_seed(seed, vec![circuit.clone()]);
    assert!(!relay.offer_seeds(now));
    assert!(!relay.candidates.contains_key(&seed));

    relay.add_seed(seed, vec![circuit, direct.clone()]);
    assert!(relay.offer_seeds(now));
    let candidate = &relay.candidates[&seed];
    assert_eq!(candidate.addrs, vec![direct]);
}

#[test]
fn expired_seed_and_removed_seed_stop_being_offered() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let seed = PeerId::random();
    let addr: Multiaddr = "/ip4/127.0.0.1/tcp/3".parse().unwrap();
    relay.add_seed_with_ttl(seed, vec![addr.clone()], Duration::from_secs(10));
    relay.prune(now + Duration::from_secs(11));
    assert!(!relay.offer_seeds(now + Duration::from_secs(11)));

    relay.add_seed(seed, vec![addr]);
    relay.remove_seed(seed);
    assert!(!relay.offer_seeds(now + Duration::from_secs(12)));
}

#[test]
fn seed_ttl_also_bounds_the_derived_candidate() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let seed = PeerId::random();
    let addr: Multiaddr = "/ip4/127.0.0.1/tcp/5".parse().unwrap();
    relay.add_seed_with_ttl(seed, vec![addr], Duration::from_secs(10));
    assert!(relay.offer_seeds(now));
    assert!(relay.candidates.contains_key(&seed));
    relay.prune(now + Duration::from_secs(11));
    assert!(!relay.candidates.contains_key(&seed));
    assert!(!relay.offer_seeds(now + Duration::from_secs(11)));
}

#[test]
fn accepted_listener_close_removes_relay_and_published_address() {
    use libp2p::core::transport::ListenerId;

    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let peer = PeerId::random();
    let listener = ListenerId::next();
    relay.pending.insert(listener, peer);
    let addr: Multiaddr = format!("/ip4/127.0.0.1/tcp/1/p2p/{peer}/p2p-circuit")
        .parse()
        .unwrap();
    let second: Multiaddr = format!("/ip4/127.0.0.1/tcp/2/p2p/{peer}/p2p-circuit")
        .parse()
        .unwrap();
    assert_eq!(relay.on_reserved(listener, addr.clone()), Some(peer));
    assert_eq!(relay.on_reserved(listener, second.clone()), Some(peer));
    assert!(relay.relays.contains_key(&peer));
    assert_eq!(relay.published(), &[addr, second]);

    match relay.on_listener_closed(listener, true) {
        Some(ClosedListener::Removed(removed)) => assert_eq!(removed, peer),
        _ => panic!("accepted listener close must report the removed relay"),
    }
    assert!(!relay.relays.contains_key(&peer));
    assert!(relay.published().is_empty());
}

#[test]
fn refused_reservation_backs_off_but_dial_failure_does_not() {
    use libp2p::core::transport::ListenerId;

    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let refused = PeerId::random();
    let refused_listener = ListenerId::next();
    relay.pending.insert(refused_listener, refused);
    assert!(matches!(
        relay.on_listener_closed(refused_listener, true),
        Some(ClosedListener::Failed(peer)) if peer == refused
    ));
    assert!(relay.backoff.contains_key(&refused));

    let unreachable = PeerId::random();
    let unreachable_listener = ListenerId::next();
    relay.pending.insert(unreachable_listener, unreachable);
    assert!(matches!(
        relay.on_listener_closed(unreachable_listener, false),
        Some(ClosedListener::Failed(peer)) if peer == unreachable
    ));
    assert!(!relay.backoff.contains_key(&unreachable));
}

#[test]
fn relay_disconnect_clears_accepted_listener_state() {
    use libp2p::core::transport::ListenerId;

    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let peer = PeerId::random();
    let listener = ListenerId::next();
    relay.pending.insert(listener, peer);
    let addr: Multiaddr = format!("/ip4/127.0.0.1/tcp/1/p2p/{peer}/p2p-circuit")
        .parse()
        .unwrap();
    relay.on_reserved(listener, addr);
    assert!(relay.on_relay_disconnected(peer));
    assert!(relay.published().is_empty());
    assert!(relay.on_listener_closed(listener, false).is_none());
}

#[test]
fn excluded_peer_is_not_auto_candidate_until_explicitly_seeded() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let peer = PeerId::random();
    let addr: Multiaddr = "/ip4/127.0.0.1/tcp/7".parse().unwrap();
    relay.exclude_peer(peer, None);
    relay.on_peer_identified(peer, vec![addr.clone()], true, false);
    assert!(!relay.candidates.contains_key(&peer));

    assert!(relay.add_seed(peer, vec![addr.clone()]));
    assert!(!relay.excluded.contains_key(&peer));
    relay.candidates.remove(&peer);
    relay.on_peer_identified(peer, vec![addr], true, false);
    assert!(relay.candidates.contains_key(&peer));
}

#[test]
fn seed_insertion_reports_rejection() {
    let mut relay = AutoRelay::new(Config::default(), Instant::now());
    assert!(!relay.add_seed(PeerId::random(), Vec::new()));
    let circuit: Multiaddr = format!("/ip4/127.0.0.1/tcp/1/p2p/{}/p2p-circuit", PeerId::random())
        .parse()
        .unwrap();
    assert!(!relay.add_seed(PeerId::random(), vec![circuit]));
}

#[test]
fn seed_dirty_bypasses_interval_only_until_offered() {
    let now = Instant::now();
    let mut relay = AutoRelay::new(Config::default(), now);
    let seed = PeerId::random();
    let addr: Multiaddr = "/ip4/127.0.0.1/tcp/4".parse().unwrap();
    relay.add_seed(seed, vec![addr]);
    assert!(relay.seed_dirty);
    assert!(relay.offer_seeds(now));
    relay.seed_dirty = false;
    assert!(!relay.offer_seeds(now));
}

// The two candidate-count setters clamp against each other, and a public field
// assignment must not be able to leave `min_candidates > max_candidates`.
#[test]
fn candidate_counts_clamp_as_expected() {
    let mut cfg = Config::default();
    cfg.set_max_candidates(2);
    assert_eq!(cfg.min_candidates, 2, "max lowers a higher min");

    let mut cfg = Config::default();
    cfg.set_min_candidates(100);
    assert_eq!(cfg.min_candidates, 20, "min is capped at max");

    let now = Instant::now();
    let cfg = Config {
        min_candidates: 99,
        max_candidates: 3,
        ..Config::default()
    };
    let relay = AutoRelay::new(cfg, now);
    assert_eq!(relay.config.min_candidates, 3);
    assert_eq!(relay.config.max_candidates, 3);
}
