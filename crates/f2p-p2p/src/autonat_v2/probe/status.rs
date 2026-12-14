//! One address's accumulated dial outcomes, refusal streak and recent-dial
//! history.

use std::{collections::HashMap, time::Duration};

use libp2p::Multiaddr;
use tokio::time::Instant;

use crate::autonat_v2::Reachability;

// Probing constants.

/// How long a refused address is left alone.
pub(crate) const RECENT_PROBE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Refusals in a row before an address is left alone.
pub(crate) const MAX_CONSECUTIVE_REFUSALS: usize = 5;
/// Maximum recent dials retained per address.
pub(crate) const MAX_RECENT_DIALS_PER_ADDR: usize = 10;
/// Dial results needed to reach confidence.
pub(crate) const TARGET_CONFIDENCE: i64 = 3;
/// Result margin needed to classify an address.
pub(crate) const MIN_CONFIDENCE: i64 = 2;
/// Recent-dial history window: target confidence plus two.
pub(crate) const MAX_RECENT_DIALS_WINDOW: usize = TARGET_CONFIDENCE as usize + 2;
/// Interval between probes once an address has high confidence.
pub(crate) const HIGH_CONFIDENCE_ADDR_PROBE_INTERVAL: Duration = Duration::from_secs(60 * 60);

impl crate::AutoNatV2Timing {
    /// Time-to-live of a probe result: the recent-dials window times the
    /// high-confidence probe interval, derived from the configured value.
    pub(crate) fn max_probe_result_ttl(&self) -> Duration {
        self.high_confidence_probe_interval * MAX_RECENT_DIALS_WINDOW as u32
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DialOutcome {
    pub(crate) success: bool,
    pub(crate) at: Instant,
}

/// One address's status.
#[derive(Debug, Default)]
pub(crate) struct AddrStatus {
    /// The primary address of this address's thin-waist group, if this
    /// address is a secondary transport sharing the same `ip:port` socket.
    pub(crate) primary: Option<Multiaddr>,
    last_refusal_time: Option<Instant>,
    consecutive_refusals: usize,
    dial_times: Vec<Instant>,
    pub(crate) outcomes: Vec<DialOutcome>,
}

impl AddrStatus {
    /// Return the address's reachability plus its success and failure
    /// counts.
    ///
    /// A secondary transport inherits Public from its primary: the socket is
    /// confirmed open at the network level, and per-protocol failures at the
    /// probing peer do not say the port is blocked. Private and Unknown
    /// primaries are **not** inherited.
    pub(crate) fn reachability_and_counts(
        statuses: &HashMap<Multiaddr, AddrStatus>,
        addr: &Multiaddr,
    ) -> (Reachability, i64, i64) {
        let Some(s) = statuses.get(addr) else {
            return (Reachability::Unknown, 0, 0);
        };
        let successes = s.outcomes.iter().filter(|o| o.success).count() as i64;
        let failures = s.outcomes.len() as i64 - successes;
        if let Some(primary) = &s.primary
            && AddrStatus::reachability(statuses, primary) == Reachability::Public
        {
            return (Reachability::Public, successes, failures);
        }
        if successes - failures >= MIN_CONFIDENCE {
            return (Reachability::Public, successes, failures);
        }
        if failures - successes >= MIN_CONFIDENCE {
            return (Reachability::Private, successes, failures);
        }
        (Reachability::Unknown, successes, failures)
    }

    pub(crate) fn reachability(
        statuses: &HashMap<Multiaddr, AddrStatus>,
        addr: &Multiaddr,
    ) -> Reachability {
        AddrStatus::reachability_and_counts(statuses, addr).0
    }

    /// Required probe count. `primary_public` is the snapshotted answer to
    /// "is my primary Public", taken before the mutable pass so both maps can
    /// be read independently.
    pub(crate) fn required_probe_count(
        &mut self,
        primary_public: bool,
        now: Instant,
        timing: crate::AutoNatV2Timing,
    ) -> usize {
        if primary_public {
            return 0;
        }
        if self.consecutive_refusals >= MAX_CONSECUTIVE_REFUSALS {
            if let Some(t) = self.last_refusal_time
                && now.duration_since(t) < timing.recent_probe_interval
            {
                return 0;
            }
            // Clear the refusal streak once the recent-probe interval has
            // passed.
            self.last_refusal_time = None;
            self.consecutive_refusals = 0;
        }
        if self.recent_dial_count(now, timing) >= MAX_RECENT_DIALS_PER_ADDR {
            return 0;
        }
        self.required_probe_count_for_confirmation(primary_public, now, timing)
    }

    /// Required probe count to reach or keep confidence.
    fn required_probe_count_for_confirmation(
        &self,
        primary_public: bool,
        now: Instant,
        timing: crate::AutoNatV2Timing,
    ) -> usize {
        let successes = self.outcomes.iter().filter(|o| o.success).count() as i64;
        let failures = self.outcomes.len() as i64 - successes;
        // The Public-inherited branch cannot reach here (`primary_public`
        // returned 0 above), so this is the host's own confidence.
        let _ = primary_public;
        let reachability = if successes - failures >= MIN_CONFIDENCE {
            Reachability::Public
        } else if failures - successes >= MIN_CONFIDENCE {
            Reachability::Private
        } else {
            Reachability::Unknown
        };
        let confidence = (successes - failures).abs();
        let cnt = TARGET_CONFIDENCE - confidence;
        if cnt > 0 {
            return cnt as usize;
        }
        let Some(last) = self.outcomes.last() else {
            return 0;
        };
        if now.duration_since(last.at) > timing.high_confidence_probe_interval {
            return 1;
        }
        match reachability {
            Reachability::Public if !last.success => 1,
            Reachability::Private if last.success => 1,
            Reachability::Unknown => 1,
            _ => 0,
        }
    }

    /// Record a refusal.
    pub(crate) fn add_refusal(&mut self, now: Instant) {
        self.last_refusal_time = Some(now);
        self.consecutive_refusals += 1;
    }

    /// Record a dial outcome, prune old history, and keep the window bounded.
    pub(crate) fn add_outcome(
        &mut self,
        at: Instant,
        rch: Reachability,
        window_size: usize,
        timing: crate::AutoNatV2Timing,
    ) {
        self.last_refusal_time = None;
        self.consecutive_refusals = 0;
        self.dial_times.push(at);
        // Drop dials older than the recent-probe interval.
        let keep_from = self
            .dial_times
            .iter()
            .position(|t| at.duration_since(*t) < timing.recent_probe_interval)
            .unwrap_or(self.dial_times.len());
        self.dial_times.drain(..keep_from);
        self.remove_before(at.checked_sub(timing.max_probe_result_ttl()).unwrap_or(at));
        let success = match rch {
            Reachability::Public => true,
            Reachability::Private => false,
            // Unknown outcomes are not stored.
            Reachability::Unknown => return,
        };
        self.outcomes.push(DialOutcome { success, at });
        if self.outcomes.len() > window_size {
            let excess = self.outcomes.len() - window_size;
            self.outcomes.drain(..excess);
        }
    }

    /// Drop outcomes older than the cutoff.
    pub(crate) fn remove_before(&mut self, t: Instant) {
        let end = self
            .outcomes
            .iter()
            .position(|o| !o.at.lt(&t))
            .unwrap_or(self.outcomes.len());
        self.outcomes.drain(..end);
    }

    /// Number of dials within the recent-probe interval, counted from the
    /// newest.
    fn recent_dial_count(&self, now: Instant, timing: crate::AutoNatV2Timing) -> usize {
        let mut cnt = 0;
        for t in self.dial_times.iter().rev() {
            if now.duration_since(*t) > timing.recent_probe_interval {
                break;
            }
            cnt += 1;
        }
        cnt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn secondary_inherits_public_from_primary() {
        let p = ma("/ip4/1.2.3.4/tcp/4001");
        let s = ma("/ip4/1.2.3.4/tcp/4001/ws");
        let mut statuses = HashMap::new();
        statuses.insert(p.clone(), AddrStatus::default());
        statuses.insert(
            s.clone(),
            AddrStatus {
                primary: Some(p.clone()),
                ..AddrStatus::default()
            },
        );
        // The primary reaches Public (3 successes).
        let now = Instant::now();
        let timing = crate::AutoNatV2Timing::default();
        for i in 0..3 {
            statuses.get_mut(&p).unwrap().add_outcome(
                now + Duration::from_secs(i),
                Reachability::Public,
                MAX_RECENT_DIALS_WINDOW,
                timing,
            );
        }
        assert_eq!(
            AddrStatus::reachability(&statuses, &p),
            Reachability::Public
        );
        // No outcomes of its own, yet Public through the primary.
        assert_eq!(
            AddrStatus::reachability(&statuses, &s),
            Reachability::Public
        );
        // And a Public primary means the secondary needs no probe.
        let public = true;
        assert_eq!(
            statuses
                .get_mut(&s)
                .unwrap()
                .required_probe_count(public, now, timing)
                .checked_sub(0),
            Some(0)
        );
    }

    #[test]
    fn confidence_thresholds_match_expected() {
        let a = ma("/ip4/1.2.3.4/tcp/4001");
        let now = Instant::now();
        let timing = crate::AutoNatV2Timing::default();
        let mut statuses = HashMap::new();
        statuses.insert(a.clone(), AddrStatus::default());
        // Two successes and one failure: |diff| = 1 < minConfidence 2.
        let s = statuses.get_mut(&a).unwrap();
        s.add_outcome(now, Reachability::Public, MAX_RECENT_DIALS_WINDOW, timing);
        s.add_outcome(now, Reachability::Public, MAX_RECENT_DIALS_WINDOW, timing);
        s.add_outcome(now, Reachability::Private, MAX_RECENT_DIALS_WINDOW, timing);
        assert_eq!(
            AddrStatus::reachability(&statuses, &a),
            Reachability::Unknown
        );
        // Three successes: Public.
        statuses.get_mut(&a).unwrap().add_outcome(
            now,
            Reachability::Public,
            MAX_RECENT_DIALS_WINDOW,
            timing,
        );
        assert_eq!(
            AddrStatus::reachability(&statuses, &a),
            Reachability::Public
        );
    }

    #[test]
    fn outcome_window_and_ttl_match_expected() {
        let now = Instant::now();
        let timing = crate::AutoNatV2Timing::default();
        let mut s = AddrStatus::default();
        for i in 0..10 {
            s.add_outcome(
                now + Duration::from_secs(i),
                if i % 2 == 0 {
                    Reachability::Public
                } else {
                    Reachability::Private
                },
                MAX_RECENT_DIALS_WINDOW,
                timing,
            );
        }
        assert!(s.outcomes.len() <= MAX_RECENT_DIALS_WINDOW);
        // Results older than maxProbeResultTTL are dropped.
        s.remove_before(now + timing.max_probe_result_ttl() + Duration::from_secs(1));
        assert!(s.outcomes.is_empty());
    }

    #[test]
    fn timing_defaults_match_expected_and_derive_the_ttl() {
        let timing = crate::AutoNatV2Timing::default();
        assert_eq!(
            timing.reachability_refresh_interval,
            Duration::from_secs(5 * 60)
        );
        assert_eq!(timing.recent_probe_interval, Duration::from_secs(10 * 60));
        assert_eq!(
            timing.high_confidence_probe_interval,
            Duration::from_secs(60 * 60)
        );
        assert_eq!(
            timing.max_probe_result_ttl(),
            Duration::from_secs(MAX_RECENT_DIALS_WINDOW as u64 * 60 * 60)
        );
    }
}
