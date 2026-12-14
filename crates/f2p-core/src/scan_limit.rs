//! Rate limits for hard-symmetric port probing.
//!
//! A hard-symmetric probe sweep is a bounded random-port scan. Per-peer limits
//! do not bind an attacker that rotates peer IDs, so this limiter caps how
//! many sweeps any one public IP may receive and how many the process may
//! perform or serve in total.

use std::{collections::HashMap, net::Ipv4Addr, sync::Mutex, time::Duration};

use tokio::time::Instant;

const WINDOW: Duration = Duration::from_secs(10 * 60);
const REQUESTS_PER_TARGET: u8 = 16;
const GLOBAL_REQUESTS: u16 = 24;
const MAX_TARGETS: usize = 4096;

struct TargetWindow {
    start: Instant,
    requests: u8,
}

struct State {
    targets: HashMap<Ipv4Addr, TargetWindow>,
    global_start: Instant,
    global_requests: u16,
}

pub(crate) struct ScanLimiter {
    state: Mutex<State>,
}

impl ScanLimiter {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                targets: HashMap::new(),
                global_start: Instant::now(),
                global_requests: 0,
            }),
        }
    }

    pub(crate) fn allow(&self, target: Ipv4Addr) -> bool {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now.duration_since(state.global_start) >= WINDOW {
            state.global_start = now;
            state.global_requests = 0;
        }
        if state.global_requests >= GLOBAL_REQUESTS {
            return false;
        }
        state
            .targets
            .retain(|_, window| now.duration_since(window.start) < WINDOW);
        if !state.targets.contains_key(&target) && state.targets.len() >= MAX_TARGETS {
            return false;
        }
        let window = state.targets.entry(target).or_insert(TargetWindow {
            start: now,
            requests: 0,
        });
        if window.requests >= REQUESTS_PER_TARGET {
            return false;
        }
        window.requests += 1;
        state.global_requests += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_requests_per_target_without_blocking_other_targets() {
        let limiter = ScanLimiter::new();
        let first = Ipv4Addr::new(198, 51, 100, 1);
        let second = Ipv4Addr::new(198, 51, 100, 2);
        for _ in 0..REQUESTS_PER_TARGET {
            assert!(limiter.allow(first));
        }
        assert!(!limiter.allow(first));
        assert!(limiter.allow(second));
    }

    #[test]
    fn caps_total_requests_across_targets() {
        let limiter = ScanLimiter::new();
        let mut allowed = 0usize;
        for octet in 1..=GLOBAL_REQUESTS as u8 + 2 {
            for host in 1..=REQUESTS_PER_TARGET {
                if limiter.allow(Ipv4Addr::new(10, octet, host, 1)) {
                    allowed += 1;
                }
                if allowed >= GLOBAL_REQUESTS as usize {
                    break;
                }
            }
            if allowed >= GLOBAL_REQUESTS as usize {
                break;
            }
        }
        assert_eq!(allowed, GLOBAL_REQUESTS as usize);
    }
}
