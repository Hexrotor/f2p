//! Connection admission limiters: the per-prefix concurrent-connection
//! limiter and the token-bucket connection rate limiter. Kept apart from the
//! scope accounting in `src/rcmgr.rs` because they are the two checks that run
//! *before* any scope is created.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Instant,
};
pub(crate) struct ConnLimiter {
    /// Most specific first.
    network_prefix_v4: Vec<(Ipv4Addr, u8, usize)>,
    network_prefix_v6: Vec<(Ipv6Addr, u8, usize)>,
    conns_per_prefix_v4: Vec<usize>,
    conns_per_prefix_v6: Vec<usize>,
    subnet_v4: Vec<(u8, usize, HashMap<u32, usize>)>,
    subnet_v6: Vec<(u8, usize, HashMap<u128, usize>)>,
}

impl ConnLimiter {
    /// Defaults: 8 concurrent connections per /32 (v4) or /56 (v6), 64 per
    /// /48, and loopback unlimited.
    pub(crate) fn new() -> Self {
        Self {
            network_prefix_v4: vec![(Ipv4Addr::new(127, 0, 0, 0), 8, usize::MAX)],
            network_prefix_v6: vec![(Ipv6Addr::LOCALHOST, 128, usize::MAX)],
            conns_per_prefix_v4: vec![0],
            conns_per_prefix_v6: vec![0],
            subnet_v4: vec![(32, 8, HashMap::new())],
            subnet_v6: vec![(56, 8, HashMap::new()), (48, 64, HashMap::new())],
        }
    }

    /// Admit a connection: a network-prefix match short-circuits the subnet
    /// limits; otherwise every subnet limit must pass before any counter
    /// moves.
    pub(crate) fn add(&mut self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                for (i, (net, bits, limit)) in self.network_prefix_v4.iter().enumerate() {
                    if v4_in_prefix(v4, *net, *bits) {
                        if self.conns_per_prefix_v4[i] + 1 > *limit {
                            return false;
                        }
                        self.conns_per_prefix_v4[i] += 1;
                        return true;
                    }
                }
                let mut hits = Vec::with_capacity(self.subnet_v4.len());
                for (bits, limit, counts) in &self.subnet_v4 {
                    let key = v4_prefix_key(v4, *bits);
                    if counts.get(&key).copied().unwrap_or(0) + 1 > *limit {
                        return false;
                    }
                    hits.push(key);
                }
                for (i, key) in hits.into_iter().enumerate() {
                    *self.subnet_v4[i].2.entry(key).or_insert(0) += 1;
                }
                true
            }
            IpAddr::V6(v6) => {
                for (i, (net, bits, limit)) in self.network_prefix_v6.iter().enumerate() {
                    if v6_in_prefix(v6, *net, *bits) {
                        if self.conns_per_prefix_v6[i] + 1 > *limit {
                            return false;
                        }
                        self.conns_per_prefix_v6[i] += 1;
                        return true;
                    }
                }
                let mut hits = Vec::with_capacity(self.subnet_v6.len());
                for (bits, limit, counts) in &self.subnet_v6 {
                    let key = v6_prefix_key(v6, *bits);
                    if counts.get(&key).copied().unwrap_or(0) + 1 > *limit {
                        return false;
                    }
                    hits.push(key);
                }
                for (i, key) in hits.into_iter().enumerate() {
                    *self.subnet_v6[i].2.entry(key).or_insert(0) += 1;
                }
                true
            }
        }
    }

    /// Release a connection slot.
    pub(crate) fn remove(&mut self, ip: IpAddr) {
        match ip {
            IpAddr::V4(v4) => {
                for (i, (net, bits, _)) in self.network_prefix_v4.iter().enumerate() {
                    if v4_in_prefix(v4, *net, *bits) {
                        self.conns_per_prefix_v4[i] = self.conns_per_prefix_v4[i].saturating_sub(1);
                        return;
                    }
                }
                for (bits, _, counts) in self.subnet_v4.iter_mut() {
                    let key = v4_prefix_key(v4, *bits);
                    if let Some(c) = counts.get_mut(&key) {
                        *c = c.saturating_sub(1);
                        if *c == 0 {
                            counts.remove(&key);
                        }
                    }
                }
            }
            IpAddr::V6(v6) => {
                for (i, (net, bits, _)) in self.network_prefix_v6.iter().enumerate() {
                    if v6_in_prefix(v6, *net, *bits) {
                        self.conns_per_prefix_v6[i] = self.conns_per_prefix_v6[i].saturating_sub(1);
                        return;
                    }
                }
                for (bits, _, counts) in self.subnet_v6.iter_mut() {
                    let key = v6_prefix_key(v6, *bits);
                    if let Some(c) = counts.get_mut(&key) {
                        *c = c.saturating_sub(1);
                        if *c == 0 {
                            counts.remove(&key);
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn v4_prefix_key(ip: Ipv4Addr, bits: u8) -> u32 {
    let raw = u32::from(ip);
    if bits == 0 {
        0
    } else {
        raw & (u32::MAX << (32 - bits))
    }
}

fn v4_in_prefix(ip: Ipv4Addr, net: Ipv4Addr, bits: u8) -> bool {
    v4_prefix_key(ip, bits) == v4_prefix_key(net, bits)
}

pub(crate) fn v6_prefix_key(ip: Ipv6Addr, bits: u8) -> u128 {
    let raw = u128::from(ip);
    if bits == 0 {
        0
    } else {
        raw & (u128::MAX << (128 - bits))
    }
}

fn v6_in_prefix(ip: Ipv6Addr, net: Ipv6Addr, bits: u8) -> bool {
    v6_prefix_key(ip, bits) == v6_prefix_key(net, bits)
}

/// The token-bucket connection rate limiter with its default configuration:
/// 0.2 rps with a burst of 16 per /32 (v4), 0.2/16 per /56, 0.5/80 per /48,
/// unlimited for loopback.
pub(crate) struct RateLimiter {
    v4: Vec<(u8, f64, f64)>,
    v6: Vec<(u8, f64, f64)>,
    buckets_v4: HashMap<u32, (f64, Instant)>,
    buckets_v6: HashMap<u128, (f64, Instant)>,
}

impl RateLimiter {
    pub(crate) fn new() -> Self {
        Self {
            v4: vec![(32, 0.2, 16.0)],
            v6: vec![(56, 0.2, 16.0), (48, 0.5, 80.0)],
            buckets_v4: HashMap::new(),
            buckets_v6: HashMap::new(),
        }
    }

    /// `true` when the connection may proceed.
    pub(crate) fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        match ip {
            IpAddr::V4(v4) if v4.is_loopback() => true,
            IpAddr::V6(v6) if v6.is_loopback() => true,
            IpAddr::V4(v4) => self.v4.iter().all(|(bits, rps, burst)| {
                take_token(
                    &mut self.buckets_v4,
                    v4_prefix_key(v4, *bits),
                    *rps,
                    *burst,
                    now,
                )
            }),
            // Each bucket is consumed as it passes, so a failure on a later
            // (wider) bucket leaves the earlier one charged.
            IpAddr::V6(v6) => {
                for (bits, rps, burst) in &self.v6 {
                    let key = v6_prefix_key(v6, *bits);
                    if !take_token128(&mut self.buckets_v6, key, *rps, *burst, now) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

/// One bucket: `burst` tokens, refilled at `rps`, starting full. Returns
/// `false` without consuming when empty.
fn take_token(
    buckets: &mut HashMap<u32, (f64, Instant)>,
    key: u32,
    rps: f64,
    burst: f64,
    now: Instant,
) -> bool {
    let (tokens, last) = buckets.entry(key).or_insert((burst, now));
    let elapsed = now.saturating_duration_since(*last).as_secs_f64();
    *tokens = (*tokens + elapsed * rps).min(burst);
    *last = now;
    if *tokens < 1.0 {
        return false;
    }
    *tokens -= 1.0;
    true
}

/// The `u128` twin of [`take_token`], for IPv6 prefix keys.
fn take_token128(
    buckets: &mut HashMap<u128, (f64, Instant)>,
    key: u128,
    rps: f64,
    burst: f64,
    now: Instant,
) -> bool {
    let (tokens, last) = buckets.entry(key).or_insert((burst, now));
    let elapsed = now.saturating_duration_since(*last).as_secs_f64();
    *tokens = (*tokens + elapsed * rps).min(burst);
    *last = now;
    if *tokens < 1.0 {
        return false;
    }
    *tokens -= 1.0;
    true
}
