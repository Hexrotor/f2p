use super::*;

fn limits(memory: i64) -> BaseLimit {
    BaseLimit {
        streams: 10,
        streams_inbound: 4,
        streams_outbound: 6,
        conns: 4,
        conns_inbound: 2,
        conns_outbound: 2,
        fd: 4,
        memory,
    }
}

#[test]
fn memory_priority_thresholds_match_expected() {
    // The threshold is `limit * (1 + prio) / 256`.
    let mut rc = scope::Resources::new(limits(2560));
    assert!(rc.reserve_memory(10, 0).is_ok());
    // prio 0: 2560 * 1 / 256 = 10.
    assert!(rc.reserve_memory(1, 0).is_err());
    // prio 255 gets the whole limit.
    let mut rc = scope::Resources::new(limits(2560));
    assert!(rc.reserve_memory(2560, 255).is_ok());
    assert!(rc.reserve_memory(1, 255).is_err());
    // Unlimited never blocks.
    let mut rc = scope::Resources::new(limits(i64::MAX));
    assert!(rc.reserve_memory(1 << 40, 0).is_ok());
    // Negative reservations are rejected outright.
    assert!(rc.reserve_memory(-1, 0).is_err());
}

#[test]
fn stream_limits_are_directional_then_total() {
    let mut rc = scope::Resources::new(limits(0));
    assert!(rc.add_streams(1, 0).is_ok());
    assert!(rc.add_streams(3, 0).is_ok());
    assert!(rc.add_streams(1, 0).is_err(), "inbound limit of 4");
    assert!(rc.add_streams(0, 6).is_ok());
    assert!(rc.add_streams(0, 1).is_err(), "total limit of 10");
}

// `Done()` returns the charge to the whole chain: the stream scope, the peer
// scope, `transient` and `system`. Without it an inbound substream's slot is
// gone for the process lifetime, and the transient budget (128 inbound
// streams by default) eventually refuses every stream — identify, DHT,
// AutoNAT and user protocols alike.
#[test]
fn dropping_a_stream_scope_releases_every_edge() {
    let rm = ResourceManager::new();
    let peer = PeerId::random();

    // The baseline is measured after `peer_scope` has been created, since that
    // is what the first stream does anyway.
    let baseline = rm.system_stat();
    for _ in 0..5 {
        let scope = rm
            .open_stream(peer, Direction::Inbound)
            .expect("room under the default limits");
        assert_eq!(
            rm.system_stat().num_streams_inbound,
            baseline.num_streams_inbound + 1
        );
        drop(scope);
        assert_eq!(
            rm.system_stat().num_streams_inbound,
            baseline.num_streams_inbound,
            "the system scope must be whole again after the stream ends"
        );
    }

    // Far past the transient inbound budget: if any slot leaked, this would
    // fail with "cannot reserve inbound stream".
    for _ in 0..300 {
        let scope = rm
            .open_stream(peer, Direction::Inbound)
            .expect("each stream is released before the next");
        drop(scope);
    }
    assert_eq!(
        rm.system_stat().num_streams_inbound,
        baseline.num_streams_inbound
    );
}

// The garbage collector drops a peer scope whose "unused" predicate holds.
// Without it the map grows with every peer ever connected to, which on the
// public DHT is unbounded.
//
// Unused also requires no child references; here that is `Arc::strong_count
// == 1` (the map's own reference). A peer scope still held by a live child
// scope must not be dropped, or the next `peer_scope()` would hand the peer a
// second scope with a fresh budget.
#[test]
fn gc_drops_only_unused_peer_scopes() {
    let rm = ResourceManager::new();
    let idle = PeerId::random();
    let busy = PeerId::random();
    let midstream = PeerId::random();

    // The idle peer's scope is created and then released.
    drop(rm.open_stream(idle, Direction::Inbound).expect("room"));
    // The busy peer still holds a stream across the gc.
    let held = rm.open_stream(busy, Direction::Inbound).expect("room");
    // A scope that a live child still points at but whose counters are zero:
    // a live reference, which stat alone cannot see.
    let child = rm.peer_scope(midstream);
    assert_eq!(child.stat(), ScopeStat::default());

    rm.gc();
    assert_eq!(rm.peer_count(), 2, "the released scope is reclaimed");
    assert!(
        rm.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&midstream),
        "a scope a child still holds must survive the gc"
    );
    drop(child);

    // Closing the last stream makes the busy peer collectable too.
    drop(held);
    rm.gc();
    assert_eq!(rm.peer_count(), 0);
}

// With `Direction::Outbound`: the charge walks the stream scope, the peer
// scope, `transient` and `system` exactly like the inbound path, and the
// direction lands in `num_streams_outbound` (`stream/handler.rs` calls this
// from `FullyNegotiatedOutbound`). The inbound direction alone was covered.
#[test]
fn outbound_stream_is_charged_as_expected() {
    let rm = ResourceManager::new();
    let peer = PeerId::random();
    let baseline = rm.system_stat();

    let scope = rm.open_stream(peer, Direction::Outbound).expect("room");
    assert_eq!(scope.stat().num_streams_outbound, 1);
    assert_eq!(scope.stat().num_streams_inbound, 0);
    assert_eq!(
        rm.system_stat().num_streams_outbound,
        baseline.num_streams_outbound + 1
    );
    // The peer scope carries it too, which is what the per-peer stream budget
    // checks.
    assert_eq!(rm.peer_scope(peer).stat().num_streams_outbound, 1);
    drop(scope);
    assert_eq!(
        rm.system_stat().num_streams_outbound,
        baseline.num_streams_outbound
    );
}

// When the peer scope refuses the charge, `set_peer` releases nothing else —
// the connection keeps its `{transient, system}` edges and its own counter,
// so a later `Done` unwinds exactly what was taken. The node must not have
// moved the charge.
#[test]
fn set_peer_refusal_keeps_the_transient_charge() {
    let rm = ResourceManager::new();
    let peer = PeerId::random();
    // Fill the peer's connection budget (8 by default) through connections on
    // other ids, so the ninth refuses.
    let peer_limit = rm.limits().peer.conns;
    let mut held = Vec::new();
    for i in 0..peer_limit {
        let id = ConnectionId::new_unchecked(100 + i);
        let addr: Multiaddr = "/ip4/10.0.0.2/tcp/4001".parse().unwrap();
        // `open_connection` also runs the per-IP limiter, so use distinct
        // addresses to isolate the peer budget.
        let addr = format!("/ip4/10.0.{}.{}/tcp/4001", i / 250, i % 250 + 1)
            .parse()
            .unwrap_or(addr);
        rm.open_connection(id, Direction::Inbound, false, &addr)
            .expect("the system has room");
        rm.set_peer(id, peer).expect("within the peer budget");
        held.push(id);
    }
    let before = rm.system_stat();
    let id = ConnectionId::new_unchecked(999);
    let addr: Multiaddr = "/ip4/10.9.9.9/tcp/4001".parse().unwrap();
    rm.open_connection(id, Direction::Inbound, false, &addr)
        .expect("the system has room");

    // The peer is at its connection limit already, so the move is refused.
    assert!(rm.set_peer(id, peer).is_err());
    // The connection still holds its transient/system edge and its own count.
    assert_eq!(
        rm.system_stat().num_conns_inbound,
        before.num_conns_inbound + 1
    );
    rm.conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    assert_eq!(
        rm.system_stat().num_conns_inbound,
        before.num_conns_inbound,
        "a refused SetPeer must not leak the connection's original charge"
    );
    drop(held);
}

// The stream scope also exposes `Stat()` and `Done()`: `Done` is idempotent
// and `Stat` reports the live span's own counters.
#[test]
fn stream_scope_done_and_stat_match_expected() {
    let rm = ResourceManager::new();
    let peer = PeerId::random();
    let baseline = rm.system_stat();

    let mut scope = rm.open_stream(peer, Direction::Inbound).expect("room");
    let own = scope.stat();
    assert_eq!(own.num_streams_inbound, 1);
    assert_eq!(own.num_streams_outbound, 0);

    scope.done();
    assert_eq!(scope.stat(), ScopeStat::default(), "Done zeroes the scope");
    assert_eq!(
        rm.system_stat().num_streams_inbound,
        baseline.num_streams_inbound
    );

    // A second Done must not charge the edges twice.
    scope.done();
    drop(scope);
    assert_eq!(
        rm.system_stat().num_streams_inbound,
        baseline.num_streams_inbound
    );
}

// `set_peer` moves the connection's charge from the transient scope to the
// peer scope once the handshake names the peer. Until then the per-peer
// connection limit is unused; after it, the peer's budget governs the
// connection.
#[test]
fn connection_is_charged_to_the_peer_after_establish() {
    let rm = ResourceManager::new();
    let peer = PeerId::random();
    let id = ConnectionId::new_unchecked(1);
    let addr: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();

    rm.open_connection(id, Direction::Inbound, true, &addr)
        .expect("room");
    let before = rm.system_stat();
    assert_eq!(before.num_conns_inbound, 1);
    rm.set_peer(id, peer).expect("the peer has room");

    // The peer scope now carries the connection; the system scope's total is
    // unchanged because the charge moved rather than doubled.
    let peer_scope = rm.peer_scope(peer);
    assert_eq!(peer_scope.stat().num_conns_inbound, 1);
    assert_eq!(rm.system_stat().num_conns_inbound, before.num_conns_inbound);

    // Dropping the connection releases it from the peer side and not twice
    // from the transient side.
    rm.conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    assert_eq!(peer_scope.stat().num_conns_inbound, 0);
    assert_eq!(rm.system_stat().num_conns_inbound, 0);
}

// The transport charges a file descriptor for TCP, not for QUIC.
#[test]
fn quic_connections_do_not_charge_an_fd() {
    let rm = ResourceManager::new();
    let id = ConnectionId::new_unchecked(2);
    let quic: Multiaddr = "/ip4/10.0.0.1/udp/4001/quic-v1".parse().unwrap();
    rm.open_connection(id, Direction::Inbound, uses_fd(&quic), &quic)
        .expect("room");
    assert_eq!(rm.system_stat().num_fd, 0);

    let tcp: Multiaddr = "/ip4/10.0.0.1/tcp/4001".parse().unwrap();
    assert!(uses_fd(&tcp));
    assert!(!uses_fd(&quic));
}

#[test]
fn conn_limits_count_direction_total_and_fd() {
    let mut rc = scope::Resources::new(limits(0));
    assert!(rc.add_conns(1, 0, 1).is_ok());
    assert!(rc.add_conns(1, 0, 1).is_ok());
    assert!(rc.add_conns(1, 0, 1).is_err(), "inbound limit of 2");
    assert!(rc.add_conns(0, 2, 2).is_ok());
    assert!(rc.add_conns(0, 1, 1).is_err(), "total limit of 4");
    // FD is checked even when the counts have room.
    let mut rc = scope::Resources::new(BaseLimit {
        conns: 100,
        conns_inbound: 100,
        fd: 1,
        ..BaseLimit::ZERO
    });
    assert!(rc.add_conns(1, 0, 1).is_ok());
    assert!(rc.add_conns(1, 0, 1).is_err(), "fd limit of 1");
}

#[test]
fn conn_limiter_matches_expected_defaults() {
    // 8 per /32, 8 per /56, 64 per /48, loopback unlimited.
    let mut cl = ConnLimiter::new();
    let a: IpAddr = "1.2.3.4".parse().unwrap();
    let b: IpAddr = "1.2.3.5".parse().unwrap();
    for _ in 0..8 {
        assert!(cl.add(a));
    }
    assert!(!cl.add(a), "the 9th connection from one IP is blocked");
    assert!(cl.add(b), "a different IP has its own budget");
    for _ in 0..1000 {
        assert!(
            cl.add("127.0.0.1".parse().unwrap()),
            "loopback is unlimited"
        );
    }
    cl.remove(a);
    assert!(cl.add(a), "removing one frees exactly one slot");
    // /48 is capped at 64 across its /56s. `i << 72` varies the last byte
    // of the /56 prefix (bits 48..55), so each address is its own /56 but
    // all 100 share the /48.
    let mut cl = ConnLimiter::new();
    let mut ok = 0;
    for i in 0..100u128 {
        if cl.add(IpAddr::V6(std::net::Ipv6Addr::from(
            0x2001_0db8_0000_0000u128 | (i << 72),
        ))) {
            ok += 1;
        }
    }
    assert_eq!(ok, 64, "the /48 limit caps the /56 budgets");
}

#[test]
fn rate_limiter_starts_full_and_refills() {
    // 0.2 rps, burst 16 per /32.
    let mut rl = RateLimiter::new();
    let ip: IpAddr = "9.9.9.9".parse().unwrap();
    let t0 = Instant::now();
    for _ in 0..16 {
        assert!(rl.allow(ip, t0));
    }
    assert!(!rl.allow(ip, t0), "burst exhausted");
    // After 5 s, 0.2 * 5 = 1 token.
    assert!(rl.allow(ip, t0 + std::time::Duration::from_secs(5)));
    assert!(!rl.allow(ip, t0 + std::time::Duration::from_secs(5)));
    assert!(
        rl.allow("127.0.0.1".parse().unwrap(), t0),
        "loopback is unlimited"
    );
}

#[test]
fn auto_scale_matches_expected_formula() {
    // The scaling formula is base + ((inc * MiB) >> 10), base alone at or
    // below 128 MiB.
    let cfg = DEFAULT_LIMITS;
    let small = scale(&cfg, 64 << 20, 100);
    assert_eq!(small.system.streams, DEFAULT_LIMITS.system.base.streams);
    let big = scale(&cfg, 1 << 30, 100);
    assert_eq!(
        big.system.streams,
        DEFAULT_LIMITS.system.base.streams
            + ((DEFAULT_LIMITS.system.increase.streams * 1024) >> 10)
    );
    // FD scaling: `max(int(inc.FDFraction*numFD), base.FD)`.
    let fd = scale(&cfg, 1 << 30, 4096);
    assert_eq!(
        fd.transient.fd,
        ((0.25 * 4096.0) as usize).max(DEFAULT_LIMITS.transient.base.fd)
    );
    // On Windows the FD count is `MaxInt`, so the fraction dominates.
    let fd = scale(&cfg, 1 << 30, usize::MAX / 2);
    assert!(fd.system.fd > 0);
}
