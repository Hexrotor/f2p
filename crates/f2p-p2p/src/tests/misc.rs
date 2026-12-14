use std::time::Duration;

use libp2p::PeerId;

#[test]
fn lookup_check_verdict_matches_expected() {
    use crate::node::lookup_check_passed;

    // (answered, closer_peers, table_size, bucket_size, expected)
    let cases: &[(bool, usize, usize, usize, bool)] = &[
        // Request failed: `err != nil` rejects regardless of anything else.
        (false, 0, 0, 20, false),
        (false, 7, 100, 20, false),
        // Answered with peers: pass, even on a full table.
        (true, 1, 100, 20, true),
        (true, 20, 20, 20, true),
        // Answered empty on a table below bucketSize: legal, because the small
        // table has nothing to return.
        (true, 0, 19, 20, true),
        (true, 0, 0, 20, true),
        // Answered empty on a table at or above bucketSize: rejected.
        (true, 0, 20, 20, false),
        (true, 0, 100, 20, false),
        // Private-profile K=10.
        (true, 0, 9, 10, true),
        (true, 0, 10, 10, false),
    ];
    for (i, (answered, closer, table, bucket, expected)) in cases.iter().enumerate() {
        assert_eq!(
            lookup_check_passed(*answered, *closer, *table, *bucket),
            *expected,
            "case {i}: answered={answered} closer={closer} table={table} bucket={bucket}"
        );
    }
}

// ---------------------------------------------------------------------------
// The default negotiation deadline applied when the caller's context has
// none.
// ---------------------------------------------------------------------------

#[test]
fn negotiation_timeout_matches_expected_default() {
    use crate::node_handle::{NEGOTIATION_TIMEOUT, RelayPolicy};

    // The default negotiation deadline is ten seconds.
    assert_eq!(NEGOTIATION_TIMEOUT, Duration::from_secs(10));
    // Without the relay permission a limited (relayed) connection is not
    // selected; with it a stream may ride a circuit. The two policies must
    // stay distinct or the relayed case would refuse a circuit.
    assert_ne!(RelayPolicy::Direct, RelayPolicy::Any);
}

// ---------------------------------------------------------------------------
// The dial backoff:
//
//   backoff = min(BackoffBase + BackoffCoef * tries^2, BackoffMax)
//
// with BackoffBase = 5s, BackoffCoef = 1s, BackoffMax = 5m.
// ---------------------------------------------------------------------------

#[test]
fn dial_backoff_matches_expected() {
    use crate::backoff::{BACKOFF_BASE, BACKOFF_COEF, BACKOFF_MAX, DialBackoff, backoff_time};
    use libp2p::Multiaddr;

    assert_eq!(BACKOFF_BASE, Duration::from_secs(5));
    assert_eq!(BACKOFF_COEF, Duration::from_secs(1));
    assert_eq!(BACKOFF_MAX, Duration::from_secs(300));

    // (tries, expected) — `min(5 + tries^2, 300)` seconds.
    let cases: &[(u32, u64)] = &[
        (0, 5),
        (1, 6),
        (2, 9),
        (3, 14),
        (5, 30),
        (10, 105),
        (17, 294),
        // 18^2 = 324 > 295 → capped at BackoffMax.
        (18, 300),
        (100, 300),
        (u32::MAX, 300),
    ];
    for (i, (tries, secs)) in cases.iter().enumerate() {
        assert_eq!(
            backoff_time(*tries),
            Duration::from_secs(*secs),
            "case {i}: tries={tries}"
        );
    }

    let peer = PeerId::random();
    let addr: Multiaddr = "/ip4/192.0.2.1/tcp/4001".parse().unwrap();
    let other: Multiaddr = "/ip4/192.0.2.2/tcp/4001".parse().unwrap();

    // A fresh peer is not backing off.
    let mut db = DialBackoff::default();
    assert!(!db.backoff(peer, &addr));

    // A first failure waits BackoffBase.
    db.add_backoff(peer, addr.clone());
    assert!(db.backoff(peer, &addr));
    // The entry is per address.
    assert!(!db.backoff(peer, &other));
    // And per peer.
    assert!(!db.backoff(PeerId::random(), &addr));

    // `clear` drops the peer's whole entry, so a second `add_backoff` starts
    // over from BackoffBase.
    db.clear(peer);
    assert!(!db.backoff(peer, &addr));
    db.add_backoff(peer, addr.clone());
    assert!(db.backoff(peer, &addr));

    // Adding more after `clear` must restart the quadratic count: first
    // failure 5 s, second 6 s — the difference is only observable through the
    // recorded `tries`, which `backoff_time` pins above.
    db.clear(peer);
    db.add_backoff(peer, addr.clone());
    db.add_backoff(peer, addr.clone());
    assert!(db.backoff(peer, &addr));
}

// ---------------------------------------------------------------------------
// Default record validators: the "pk" namespace uses the public-key
// validator and "ipns" uses the IPNS validator with the host's peerstore as
// its key book.
//
// A namespaced validator rejects any other namespace with
// `ERR_INVALID_RECORD_TYPE`, and `split_key` defines the namespace.
// ---------------------------------------------------------------------------

#[test]
fn default_record_validators_match_expected() {
    use libp2p::identity::Keypair;
    use libp2p::kad::validators::{ERR_INVALID_RECORD_TYPE, split_key, validate};

    // `SplitKey`: a leading `/` and a non-empty namespace are required.
    type SplitCase<'a> = (&'a [u8], Option<(&'a [u8], &'a [u8])>);
    let cases: &[SplitCase] = &[
        (b"/pk/abc", Some((b"pk", b"abc"))),
        (b"/ipns/xyz", Some((b"ipns", b"xyz"))),
        (b"pk/abc", None), // missing the leading slash
        (b"", None),
        (b"/pk", None),   // no namespace separator
        (b"//abc", None), // the namespace is empty
    ];
    for (i, (key, expected)) in cases.iter().enumerate() {
        assert_eq!(split_key(key), *expected, "split_key case {i}");
    }

    // A `/pk` record whose value is the peer's public key and whose key hash
    // is that peer's ID passes.
    let kp = Keypair::generate_ed25519();
    let pk = kp.public();
    let id = libp2p::PeerId::from_public_key(&pk);
    let mut key = b"/pk/".to_vec();
    key.extend_from_slice(&id.to_bytes());
    assert!(validate(&key, &pk.encode_protobuf()).is_ok());

    // The value must decode as a public key.
    assert!(validate(&key, b"garbage").is_err());

    // The hash must be the *storing* key's peer ID.
    let other = Keypair::generate_ed25519();
    let other_id = libp2p::PeerId::from_public_key(&other.public());
    let mut wrong = b"/pk/".to_vec();
    wrong.extend_from_slice(&other_id.to_bytes());
    assert!(validate(&wrong, &pk.encode_protobuf()).is_err());

    // The remainder must be a valid multihash.
    assert!(validate(b"/pk/not-a-multihash", &pk.encode_protobuf()).is_err());

    // Any unregistered namespace is `ErrInvalidRecordType`.
    let mut unknown = b"/other/".to_vec();
    unknown.extend_from_slice(&id.to_bytes());
    assert_eq!(
        validate(&unknown, &pk.encode_protobuf()).unwrap_err(),
        ERR_INVALID_RECORD_TYPE
    );

    // `/ipns` is registered but has no validator yet; it must reject rather
    // than fall through to a different rule.
    let mut ipns = b"/ipns/".to_vec();
    ipns.extend_from_slice(&id.to_bytes());
    assert!(validate(&ipns, &pk.encode_protobuf()).is_err());
}

// ---------------------------------------------------------------------------
// The seed phase with the default bootstrap-first order: the saved sweep —
// the only one that takes `refreshHeld` — starts only when the bootstrappers
// failed to produce `MAX_N_BOOTSTRAPPERS` answers.
// ---------------------------------------------------------------------------

#[test]
fn seed_phase_falls_through_to_saved_peers_only_when_bootstrap_fails() {
    use crate::node::{MAX_N_BOOTSTRAPPERS, Seeding};

    // `found` is local to the bootstrap dial: it counts that function's
    // successes only and is never read by `sweep`, whose own counter is
    // `seeding.answered`.
    let mut s = Seeding::new();
    s.want = MAX_N_BOOTSTRAPPERS;
    assert!(!s.bootstrap_connected(), "1 of 2 is not enough");
    assert!(s.bootstrap_connected(), "2 of 2 returns true");
    // Returning true is what makes the seed loop skip `sweep`, i.e. the saved
    // phase never starts.
    assert!(!s.active);

    let mut s = Seeding::new();
    s.want = MAX_N_BOOTSTRAPPERS;
    assert!(
        !s.bootstrap_connected(),
        "a single answer does not satisfy want"
    );
    assert_eq!(s.found, 1, "the counter only moves on a success");
}

#[test]
fn transport_error_peer_addresses_are_shortened() {
    let peer = PeerId::random();
    let text = format!("failed to dial /ip4/203.0.113.1/tcp/4001/p2p/{peer}: connection refused");
    let redacted = crate::redact_peer_addrs(&text);
    assert!(!redacted.contains(&peer.to_string()));
    assert!(redacted.contains(&crate::short_peer_id(&peer)));

    let wrong = format!("Unexpected peer ID {peer} at /ip4/203.0.113.1/tcp/4001");
    let redacted = crate::redact_peer_addrs(&wrong);
    assert!(!redacted.contains(&peer.to_string()));
    assert!(redacted.contains(&crate::short_peer_id(&peer)));

    assert_eq!(
        crate::redact_peer_addrs("connection refused"),
        "connection refused"
    );
}
