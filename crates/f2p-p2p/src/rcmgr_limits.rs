//! Default resource limits, their per-GiB scaling, and [`auto_scale`].
//!
//! Every number here is the default limit table, applied through fixed
//! limits.

use std::time::Duration;

/// A base limit. Zero means "block all" in the [`LimitVal`] encoding; the
/// scaled limits never produce a zero except where the default says so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BaseLimit {
    pub streams: usize,
    pub streams_inbound: usize,
    pub streams_outbound: usize,
    pub conns: usize,
    pub conns_inbound: usize,
    pub conns_outbound: usize,
    pub fd: usize,
    pub memory: i64,
}

/// The grant per GiB.
#[derive(Debug, Clone, Copy, Default)]
pub struct BaseLimitIncrease {
    pub streams: usize,
    pub streams_inbound: usize,
    pub streams_outbound: usize,
    pub conns: usize,
    pub conns_inbound: usize,
    pub conns_outbound: usize,
    pub memory: i64,
    /// Fraction of the FD limit to grant; `0` means "do not scale FD".
    pub fd_fraction: f64,
}

/// One base/increase pair.
#[derive(Debug, Clone, Copy, Default)]
pub struct LimitPair {
    pub base: BaseLimit,
    pub increase: BaseLimitIncrease,
}

/// The scaling configuration, reduced to the fields the default table
/// actually sets.
#[derive(Debug, Clone, Default)]
pub struct ScalingLimitConfig {
    pub system: LimitPair,
    pub transient: LimitPair,
    pub allowlisted_system: LimitPair,
    pub allowlisted_transient: LimitPair,
    pub service: LimitPair,
    pub service_peer: LimitPair,
    pub protocol: LimitPair,
    pub protocol_peer: LimitPair,
    pub peer: LimitPair,
    pub conn: LimitPair,
    pub stream: LimitPair,
}

/// The flattened concrete limits: the node has no service/protocol scopes to
/// key, so only the defaults are kept.
#[derive(Debug, Clone, Default)]
pub struct ConcreteLimitConfig {
    pub system: BaseLimit,
    pub transient: BaseLimit,
    pub allowlisted_system: BaseLimit,
    pub allowlisted_transient: BaseLimit,
    pub service: BaseLimit,
    pub service_peer: BaseLimit,
    pub protocol: BaseLimit,
    pub protocol_peer: BaseLimit,
    pub peer: BaseLimit,
    pub conn: BaseLimit,
    pub stream: BaseLimit,
}

/// The default limit table.
pub const DEFAULT_LIMITS: ScalingLimitConfig = ScalingLimitConfig {
    system: LimitPair {
        base: BaseLimit {
            conns_inbound: 64,
            conns_outbound: 128,
            conns: 128,
            streams_inbound: 64 * 16,
            streams_outbound: 128 * 16,
            streams: 128 * 16,
            memory: 128 << 20,
            fd: 256,
        },
        increase: BaseLimitIncrease {
            conns_inbound: 64,
            conns_outbound: 128,
            conns: 128,
            streams_inbound: 64 * 16,
            streams_outbound: 128 * 16,
            streams: 128 * 16,
            memory: 1 << 30,
            fd_fraction: 0.0,
        },
    },
    transient: LimitPair {
        base: BaseLimit {
            conns_inbound: 32,
            conns_outbound: 64,
            conns: 64,
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 32 << 20,
            fd: 64,
        },
        increase: BaseLimitIncrease {
            conns_inbound: 16,
            conns_outbound: 32,
            conns: 32,
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 128 << 20,
            fd_fraction: 0.25,
        },
    },
    allowlisted_system: LimitPair {
        base: BaseLimit {
            conns_inbound: 64,
            conns_outbound: 128,
            conns: 128,
            streams_inbound: 64 * 16,
            streams_outbound: 128 * 16,
            streams: 128 * 16,
            memory: 128 << 20,
            fd: 256,
        },
        increase: BaseLimitIncrease {
            conns_inbound: 64,
            conns_outbound: 128,
            conns: 128,
            streams_inbound: 64 * 16,
            streams_outbound: 128 * 16,
            streams: 128 * 16,
            memory: 1 << 30,
            fd_fraction: 1.0,
        },
    },
    allowlisted_transient: LimitPair {
        base: BaseLimit {
            conns_inbound: 32,
            conns_outbound: 64,
            conns: 64,
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 32 << 20,
            fd: 64,
        },
        increase: BaseLimitIncrease {
            conns_inbound: 16,
            conns_outbound: 32,
            conns: 32,
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 128 << 20,
            fd_fraction: 0.25,
        },
    },
    service: LimitPair {
        base: BaseLimit {
            streams_inbound: 1024,
            streams_outbound: 4096,
            streams: 4096,
            memory: 64 << 20,
            ..BaseLimit::ZERO
        },
        increase: BaseLimitIncrease {
            streams_inbound: 512,
            streams_outbound: 2048,
            streams: 2048,
            memory: 128 << 20,
            ..BaseLimitIncrease::ZERO
        },
    },
    service_peer: LimitPair {
        base: BaseLimit {
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 16 << 20,
            ..BaseLimit::ZERO
        },
        increase: BaseLimitIncrease {
            streams_inbound: 4,
            streams_outbound: 8,
            streams: 8,
            memory: 4 << 20,
            ..BaseLimitIncrease::ZERO
        },
    },
    protocol: LimitPair {
        base: BaseLimit {
            streams_inbound: 512,
            streams_outbound: 2048,
            streams: 2048,
            memory: 64 << 20,
            ..BaseLimit::ZERO
        },
        increase: BaseLimitIncrease {
            streams_inbound: 256,
            streams_outbound: 512,
            streams: 512,
            memory: 164 << 20,
            ..BaseLimitIncrease::ZERO
        },
    },
    protocol_peer: LimitPair {
        base: BaseLimit {
            streams_inbound: 64,
            streams_outbound: 128,
            streams: 256,
            memory: 16 << 20,
            ..BaseLimit::ZERO
        },
        increase: BaseLimitIncrease {
            streams_inbound: 4,
            streams_outbound: 8,
            streams: 16,
            memory: 4,
            ..BaseLimitIncrease::ZERO
        },
    },
    peer: LimitPair {
        base: BaseLimit {
            // Eight, so it matches the number of concurrent dials that may be
            // in flight.
            conns_inbound: 8,
            conns_outbound: 8,
            conns: 8,
            streams_inbound: 256,
            streams_outbound: 512,
            streams: 512,
            memory: 64 << 20,
            fd: 4,
        },
        increase: BaseLimitIncrease {
            streams_inbound: 128,
            streams_outbound: 256,
            streams: 256,
            memory: 128 << 20,
            fd_fraction: 1.0 / 64.0,
            ..BaseLimitIncrease::ZERO
        },
    },
    conn: LimitPair {
        base: BaseLimit {
            conns_inbound: 1,
            conns_outbound: 1,
            conns: 1,
            fd: 1,
            memory: 32 << 20,
            ..BaseLimit::ZERO
        },
        increase: BaseLimitIncrease::ZERO,
    },
    stream: LimitPair {
        base: BaseLimit {
            streams_inbound: 1,
            streams_outbound: 1,
            streams: 1,
            memory: 16 << 20,
            ..BaseLimit::ZERO
        },
        increase: BaseLimitIncrease::ZERO,
    },
};

impl BaseLimit {
    pub const ZERO: BaseLimit = BaseLimit {
        streams: 0,
        streams_inbound: 0,
        streams_outbound: 0,
        conns: 0,
        conns_inbound: 0,
        conns_outbound: 0,
        fd: 0,
        memory: 0,
    };
}

impl BaseLimitIncrease {
    pub const ZERO: BaseLimitIncrease = BaseLimitIncrease {
        streams: 0,
        streams_inbound: 0,
        streams_outbound: 0,
        conns: 0,
        conns_inbound: 0,
        conns_outbound: 0,
        memory: 0,
        fd_fraction: 0.0,
    };
}

/// The scaling formula: when memory exceeds 128 MiB, take
/// `mib = memory >> 20`, otherwise 0; each count becomes
/// `base + ((increase * mib) >> 10)`; the FD limit, when the fraction is
/// positive and the FD count nonzero, becomes
/// `max(inc_fd_fraction * num_fd, base.fd)`.
///
/// The parentheses are load-bearing: `>>` binds tighter than `+`, so
/// `base + (inc*mib)>>10` means `base + ((inc*mib) >> 10)`. In Rust `>>`
/// binds **looser** than `+`, so the same text would mean
/// `(base + inc*mib) >> 10`.
pub fn scale_pair(pair: &LimitPair, memory: i64, num_fd: usize) -> BaseLimit {
    let base = pair.base;
    let inc = pair.increase;
    let mib: usize = if memory > 128 << 20 {
        (memory >> 20) as usize
    } else {
        0
    };
    let mut fd = base.fd;
    if inc.fd_fraction > 0.0 && num_fd > 0 {
        fd = ((inc.fd_fraction * num_fd as f64) as usize).max(base.fd);
    }
    BaseLimit {
        streams_inbound: base.streams_inbound + ((inc.streams_inbound * mib) >> 10),
        streams_outbound: base.streams_outbound + ((inc.streams_outbound * mib) >> 10),
        streams: base.streams + ((inc.streams * mib) >> 10),
        conns_inbound: base.conns_inbound + ((inc.conns_inbound * mib) >> 10),
        conns_outbound: base.conns_outbound + ((inc.conns_outbound * mib) >> 10),
        conns: base.conns + ((inc.conns * mib) >> 10),
        memory: base.memory + ((inc.memory * mib as i64) >> 10),
        fd,
    }
}

/// Note the `stream` line: the connection increase is passed there, not the
/// stream increase. The defaults leave both increases zero, so the copy is
/// exact either way, but the parameter is reproduced as written.
pub fn scale(cfg: &ScalingLimitConfig, memory: i64, num_fd: usize) -> ConcreteLimitConfig {
    ConcreteLimitConfig {
        system: scale_pair(&cfg.system, memory, num_fd),
        transient: scale_pair(&cfg.transient, memory, num_fd),
        allowlisted_system: scale_pair(&cfg.allowlisted_system, memory, num_fd),
        allowlisted_transient: scale_pair(&cfg.allowlisted_transient, memory, num_fd),
        service: scale_pair(&cfg.service, memory, num_fd),
        service_peer: scale_pair(&cfg.service_peer, memory, num_fd),
        protocol: scale_pair(&cfg.protocol, memory, num_fd),
        protocol_peer: scale_pair(&cfg.protocol_peer, memory, num_fd),
        peer: scale_pair(&cfg.peer, memory, num_fd),
        conn: scale_pair(&cfg.conn, memory, num_fd),
        stream: scale_pair(
            &LimitPair {
                base: cfg.stream.base,
                increase: cfg.conn.increase,
            },
            memory,
            num_fd,
        ),
    }
}

/// Compute the auto-scaled limits: `scale(total_memory / 8, num_fds / 2)`.
pub fn auto_scale() -> ConcreteLimitConfig {
    scale(&DEFAULT_LIMITS, total_memory() / 8, num_fds() / 2)
}

mod sys;
#[cfg(test)]
mod tests;
pub use sys::{num_fds, total_memory};

/// A limit that may be an explicit number, "default", "unlimited", or "block
/// all".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LimitVal {
    #[default]
    Default,
    Unlimited,
    BlockAll,
    Value(i64),
}

pub const UNLIMITED: LimitVal = LimitVal::Unlimited;
pub const UNLIMITED64: LimitVal64 = LimitVal64::Unlimited;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LimitVal64 {
    #[default]
    Default,
    Unlimited,
    BlockAll,
    Value(i64),
}

/// Per-resource limits.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceLimits {
    pub streams: LimitVal,
    pub streams_inbound: LimitVal,
    pub streams_outbound: LimitVal,
    pub conns: LimitVal,
    pub conns_inbound: LimitVal,
    pub conns_outbound: LimitVal,
    pub fd: LimitVal,
    pub memory: LimitVal64,
}

/// Reserved for a session-scoped config node.
pub const _RESERVED: Duration = Duration::ZERO;
