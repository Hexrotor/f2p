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
        },
    );
    relay.candidates.insert(
        fresh,
        Candidate {
            added: now + Duration::from_secs(60),
            addrs: Vec::new(),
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
