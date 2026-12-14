//! The dial-request rate limiter and the server defaults that configure it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use libp2p::PeerId;

/// Server-side request limits.
pub(crate) const SERVER_RPM: usize = 60;
pub(crate) const SERVER_PER_PEER_RPM: usize = 12;
pub(crate) const SERVER_DIAL_DATA_RPM: usize = 12;
pub(crate) const MAX_CONCURRENT_REQUESTS_PER_PEER: usize = 2;
pub(crate) const AMPLIFICATION_ATTACK_PREVENTION_DIAL_WAIT: Duration = Duration::from_secs(3);

/// A sliding one-minute window, plus the per-peer in-progress count.
pub(crate) struct RateLimiter {
    pub(crate) closed: bool,
    reqs: Vec<(PeerId, Instant)>,
    peer_reqs: HashMap<PeerId, Vec<Instant>>,
    dial_data_reqs: Vec<Instant>,
    in_progress: HashMap<PeerId, i64>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub(crate) fn new() -> Self {
        Self {
            closed: false,
            reqs: Vec::new(),
            peer_reqs: HashMap::new(),
            dial_data_reqs: Vec::new(),
            in_progress: HashMap::new(),
        }
    }

    /// Admit a request from `p` if the per-peer concurrency limit and both
    /// one-minute windows allow it.
    pub(crate) fn accept(&mut self, p: PeerId, now: Instant) -> bool {
        if self.closed {
            return false;
        }
        self.cleanup(now);
        if self.in_progress.get(&p).copied().unwrap_or(0) >= MAX_CONCURRENT_REQUESTS_PER_PEER as i64
        {
            return false;
        }
        if self.reqs.len() >= SERVER_RPM
            || self.peer_reqs.get(&p).map_or(0, Vec::len) >= SERVER_PER_PEER_RPM
        {
            return false;
        }
        *self.in_progress.entry(p).or_default() += 1;
        self.reqs.push((p, now));
        self.peer_reqs.entry(p).or_default().push(now);
        true
    }

    /// Admit a dial-data request if the one-minute window allows it.
    pub(crate) fn accept_dial_data_request(&mut self, now: Instant) -> bool {
        if self.closed {
            return false;
        }
        self.cleanup(now);
        if self.dial_data_reqs.len() >= SERVER_DIAL_DATA_RPM {
            return false;
        }
        self.dial_data_reqs.push(now);
        true
    }

    /// Drop window entries older than one minute, including the per-peer
    /// entries.
    fn cleanup(&mut self, now: Instant) {
        let mut idx = self.reqs.len();
        for (i, (peer, time)) in self.reqs.iter().enumerate() {
            if now.duration_since(*time) >= Duration::from_secs(60) {
                let times = self.peer_reqs.entry(*peer).or_default();
                let pi = times
                    .iter()
                    .position(|t| now.duration_since(*t) < Duration::from_secs(60))
                    .unwrap_or(times.len());
                times.drain(..pi);
                if times.is_empty() {
                    self.peer_reqs.remove(peer);
                }
            } else {
                idx = i;
                break;
            }
        }
        self.reqs.drain(..idx);

        let idx = self
            .dial_data_reqs
            .iter()
            .position(|t| now.duration_since(*t) < Duration::from_secs(60))
            .unwrap_or(self.dial_data_reqs.len());
        self.dial_data_reqs.drain(..idx);
    }

    /// Decrement unconditionally — a missing entry becomes -1 — then delete it
    /// and log the BUG. The count is signed, so the type is `i64`.
    pub(crate) fn complete_request(&mut self, p: PeerId) {
        if self.closed {
            return;
        }
        let n = self.in_progress.entry(p).or_insert(0);
        *n -= 1;
        if *n <= 0 {
            if *n < 0 {
                tracing::error!(remote_peer = %crate::short_peer_id(&p), "BUG: negative in progress requests");
            }
            self.in_progress.remove(&p);
        }
    }

    /// Mark closed and drop the state.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.peer_reqs = HashMap::new();
        self.in_progress = HashMap::new();
        self.dial_data_reqs.clear();
        self.reqs.clear();
    }
}

/// Guard that completes the request on drop.
pub(crate) struct CompleteOnDrop {
    pub(crate) limiter: Arc<Mutex<RateLimiter>>,
    pub(crate) peer: PeerId,
}

impl Drop for CompleteOnDrop {
    fn drop(&mut self) {
        self.limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .complete_request(self.peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_matches_expected() {
        let t0 = Instant::now();
        let p = PeerId::random();
        let mut r = RateLimiter::new();
        // Two concurrent requests per peer are allowed, the third is not.
        assert!(r.accept(p, t0));
        assert!(r.accept(p, t0));
        assert!(!r.accept(p, t0));
        r.complete_request(p);
        assert!(r.accept(p, t0));
        // The per-peer window allows 12 per minute.
        for _ in 0..9 {
            r.complete_request(p);
            assert!(r.accept(p, t0));
        }
        r.complete_request(p);
        assert!(!r.accept(p, t0), "13th request in the window is refused");
        // One minute later the window is empty again.
        let t1 = t0 + Duration::from_secs(61);
        assert!(r.accept(p, t1));
    }

    #[test]
    fn global_rate_limit_matches_expected() {
        let t0 = Instant::now();
        let mut r = RateLimiter::new();
        for i in 0..SERVER_RPM {
            let p = PeerId::random();
            assert!(r.accept(p, t0), "{i}");
            r.complete_request(p);
        }
        assert!(!r.accept(PeerId::random(), t0));
        assert!(r.accept(PeerId::random(), t0 + Duration::from_secs(61)));
    }

    #[test]
    fn dial_data_rate_limit_matches_expected() {
        let t0 = Instant::now();
        let mut r = RateLimiter::new();
        for _ in 0..SERVER_DIAL_DATA_RPM {
            assert!(r.accept_dial_data_request(t0));
        }
        assert!(!r.accept_dial_data_request(t0));
        assert!(r.accept_dial_data_request(t0 + Duration::from_secs(61)));
    }
}
