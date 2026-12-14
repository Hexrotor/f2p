use super::*;

/// The whole default limit table.
#[test]
fn default_limits_match_expected() {
    assert_eq!(
        DEFAULT_LIMITS.system.base,
        BaseLimit {
            conns_inbound: 64,
            conns_outbound: 128,
            conns: 128,
            streams_inbound: 64 * 16,
            streams_outbound: 128 * 16,
            streams: 128 * 16,
            memory: 128 << 20,
            fd: 256,
        }
    );
    assert_eq!(DEFAULT_LIMITS.system.increase.memory, 1 << 30);
    assert_eq!(DEFAULT_LIMITS.system.increase.fd_fraction, 0.0);
    assert_eq!(
        DEFAULT_LIMITS.transient.base,
        BaseLimit {
            conns_inbound: 32,
            conns_outbound: 64,
            conns: 64,
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 32 << 20,
            fd: 64,
        }
    );
    assert_eq!(DEFAULT_LIMITS.transient.increase.fd_fraction, 0.25);
    // Peer base, including the FD of 4.
    assert_eq!(
        DEFAULT_LIMITS.peer.base,
        BaseLimit {
            conns_inbound: 8,
            conns_outbound: 8,
            conns: 8,
            streams_inbound: 256,
            streams_outbound: 512,
            streams: 512,
            memory: 64 << 20,
            fd: 4,
        }
    );
    assert_eq!(DEFAULT_LIMITS.peer.increase.fd_fraction, 1.0 / 64.0);
    // Conn and stream scopes: one of each, with the memory defaults.
    assert_eq!(DEFAULT_LIMITS.conn.base.conns, 1);
    assert_eq!(DEFAULT_LIMITS.conn.base.fd, 1);
    assert_eq!(DEFAULT_LIMITS.conn.base.memory, 32 << 20);
    assert_eq!(DEFAULT_LIMITS.stream.base.streams, 1);
    assert_eq!(DEFAULT_LIMITS.stream.base.memory, 16 << 20);
    // The protocol increase carries an unusual 164 MiB.
    assert_eq!(DEFAULT_LIMITS.protocol.increase.memory, 164 << 20);
    assert_eq!(DEFAULT_LIMITS.protocol_peer.increase.memory, 4);
}

/// The scaling function, including the `> 128 MiB` threshold and the FD
/// fraction rule.
#[test]
fn scale_matches_expected() {
    let cfg = &DEFAULT_LIMITS;
    // At exactly 128 MiB the base is used unchanged.
    let at = scale(cfg, 128 << 20, 100);
    assert_eq!(at.system.streams, cfg.system.base.streams);
    // Just above, `mebibytesAvailable` is the **whole** memory in MiB, not
    // the excess: 129 MiB → 129.
    let above = scale(cfg, (128 << 20) + (1 << 20), 100);
    assert_eq!(
        above.system.streams,
        cfg.system.base.streams + ((cfg.system.increase.streams * 129) >> 10)
    );
    // 1 GiB of allowed memory: inc * 1024 >> 10 == inc.
    let one_gib = scale(cfg, 1 << 30, 100);
    assert_eq!(
        one_gib.system.streams,
        cfg.system.base.streams + cfg.system.increase.streams
    );
    assert_eq!(
        one_gib.system.memory,
        cfg.system.base.memory + cfg.system.increase.memory
    );
    // FD: max(int(fraction * numFD), base).
    let fd = scale(cfg, 1 << 30, 10_000);
    assert_eq!(fd.transient.fd, 2_500);
    assert_eq!(fd.system.fd, cfg.system.base.fd, "the system fraction is 0");
    // With no FD information the base stands.
    let no_fd = scale(cfg, 1 << 30, 0);
    assert_eq!(no_fd.transient.fd, cfg.transient.base.fd);
}

/// The auto-scaled limits use `scale(total_memory / 8, num_fds / 2)`, so the
/// values it produces are exactly `scale`'s at those inputs.
#[test]
fn auto_scale_uses_eighth_of_memory_and_half_the_fds() {
    let got = auto_scale();
    let want = scale(&DEFAULT_LIMITS, total_memory() / 8, num_fds() / 2);
    assert_eq!(got.system, want.system);
    assert_eq!(got.peer, want.peer);
    assert_eq!(got.conn, want.conn);
}

#[test]
fn limit_val_build_semantics() {
    // `LimitVal` construction semantics.
    assert_eq!(LimitVal::Default, LimitVal::default());
    assert_eq!(LimitVal64::default(), LimitVal64::Default);
    assert_eq!(UNLIMITED, LimitVal::Unlimited);
    assert_eq!(UNLIMITED64, LimitVal64::Unlimited);
}
