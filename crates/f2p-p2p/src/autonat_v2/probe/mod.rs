//! Probe management: which address to probe next, and what its accumulated
//! results say.
//!
//! A secondary transport is linked to its primary by address key rather than
//! a shared pointer into the status map, which is not expressible here. The
//! one fact a secondary needs from its primary — "is it Public" — is
//! snapshotted before any mutation.

pub(crate) mod status;

use std::collections::HashMap;

use libp2p::{Multiaddr, multiaddr::Protocol};
use tokio::time::Instant;

use crate::autonat_v2::{AutoNatV2Timing, Reachability, ReachabilityResult, Request};
use status::AddrStatus;

/// Maximum number of addresses in one probe request.
pub(crate) const MAX_ADDRS_PER_REQUEST: usize = 10;

/// Maximum number of tracked addresses: 10 addrs per transport for 5
/// transports.
pub(crate) const MAX_TRACKED_ADDRS: usize = 50;

/// One probe: the address list of a single request.
pub(crate) type Probe = Vec<Request>;

/// The probe manager state.
pub(crate) struct ProbeManager {
    in_progress_probes: HashMap<Multiaddr, usize>,
    in_progress_probes_total: usize,
    statuses: HashMap<Multiaddr, AddrStatus>,
    primary_addrs: Vec<Multiaddr>,
    secondary_addrs: Vec<Multiaddr>,
    timing: AutoNatV2Timing,
}

impl Default for ProbeManager {
    fn default() -> Self {
        Self::new(AutoNatV2Timing::default())
    }
}

impl ProbeManager {
    pub(crate) fn new(timing: AutoNatV2Timing) -> Self {
        Self {
            in_progress_probes: HashMap::new(),
            in_progress_probes_total: 0,
            statuses: HashMap::new(),
            primary_addrs: Vec::new(),
            secondary_addrs: Vec::new(),
            timing,
        }
    }

    /// Snapshot of "this address's primary is Public" for every tracked
    /// address. Evaluated before any mutable pass.
    fn primary_public_map(&self) -> HashMap<Multiaddr, bool> {
        self.statuses
            .iter()
            .map(|(addr, s)| {
                let public = s.primary.as_ref().is_some_and(|p| {
                    AddrStatus::reachability(&self.statuses, p) == Reachability::Public
                });
                (addr.clone(), public)
            })
            .collect()
    }

    /// Remove expired results, then classify every tracked address.
    pub(crate) fn append_confirmed_addrs(
        &mut self,
        now: Instant,
    ) -> (Vec<Multiaddr>, Vec<Multiaddr>, Vec<Multiaddr>) {
        let cutoff = now
            .checked_sub(self.timing.max_probe_result_ttl())
            .unwrap_or(now);
        for s in self.statuses.values_mut() {
            s.remove_before(cutoff);
        }
        let mut reachable = Vec::new();
        let mut unreachable = Vec::new();
        let mut unknown = Vec::new();
        let keys: Vec<Multiaddr> = self
            .primary_addrs
            .iter()
            .chain(self.secondary_addrs.iter())
            .cloned()
            .collect();
        for key in keys {
            match AddrStatus::reachability(&self.statuses, &key) {
                Reachability::Public => reachable.push(key),
                Reachability::Private => unreachable.push(key),
                Reachability::Unknown => unknown.push(key),
            }
        }
        (reachable, unreachable, unknown)
    }

    /// Sort, keep existing statuses, wipe the `primary` link of every
    /// surviving address (the group may have lost its primary), then
    /// re-assign primaries.
    ///
    /// Addresses are not deduplicated here: the caller passes the local
    /// address set, which is already unique. Sorting only is kept because the
    /// code assumes it — a duplicate would just be counted twice in
    /// `primary_addrs`.
    pub(crate) fn update_addrs(&mut self, mut addrs: Vec<Multiaddr>) {
        addrs.sort();
        let mut statuses: HashMap<Multiaddr, AddrStatus> = HashMap::new();
        for addr in &addrs {
            let mut status = self.statuses.remove(addr).unwrap_or_default();
            status.primary = None;
            statuses.insert(addr.clone(), status);
        }
        self.statuses = statuses;
        assign_primary_addrs(
            &addrs,
            &mut self.statuses,
            &mut self.primary_addrs,
            &mut self.secondary_addrs,
        );
    }

    /// Choose the next request: the first under-probed primary, else the
    /// first under-probed secondary, then fill with the rest up to the
    /// per-request cap.
    pub(crate) fn get_probe(&mut self, now: Instant) -> Probe {
        let public = self.primary_public_map();
        let pr = self.get_first_probe_addr_idx(true, now, &public);
        let mut reqs;
        if let Some(idx) = pr {
            reqs = Vec::with_capacity(MAX_ADDRS_PER_REQUEST);
            reqs.push(Request {
                addr: self.primary_addrs[idx].clone(),
                send_dial_data: true,
            });
            reqs = self.append_requests_to_probe(reqs, true, idx, true, now, &public);
            reqs = self.append_requests_to_probe(reqs, false, 0, false, now, &public);
        } else {
            let Some(idx) = self.get_first_probe_addr_idx(false, now, &public) else {
                return Vec::new();
            };
            reqs = Vec::with_capacity(MAX_ADDRS_PER_REQUEST);
            reqs.push(Request {
                addr: self.secondary_addrs[idx].clone(),
                send_dial_data: true,
            });
            reqs = self.append_requests_to_probe(reqs, true, 0, false, now, &public);
            reqs = self.append_requests_to_probe(reqs, false, idx, true, now, &public);
        }
        reqs.truncate(MAX_ADDRS_PER_REQUEST);
        reqs
    }

    /// Index of the first address whose required probe count exceeds the
    /// in-progress count.
    fn get_first_probe_addr_idx(
        &mut self,
        primary: bool,
        now: Instant,
        public: &HashMap<Multiaddr, bool>,
    ) -> Option<usize> {
        let addrs = if primary {
            &self.primary_addrs
        } else {
            &self.secondary_addrs
        }
        .clone();
        for (i, a) in addrs.iter().enumerate() {
            let Some(s) = self.statuses.get_mut(a) else {
                continue;
            };
            let pc =
                s.required_probe_count(public.get(a).copied().unwrap_or(false), now, self.timing);
            if pc == 0 || self.in_progress_probes.get(a).copied().unwrap_or(0) >= pc {
                continue;
            }
            return Some(i);
        }
        None
    }

    /// Append every other address in the group that still needs probes,
    /// starting at `start`.
    fn append_requests_to_probe(
        &mut self,
        mut reqs: Probe,
        primary: bool,
        start: usize,
        skip_start: bool,
        now: Instant,
        public: &HashMap<Multiaddr, bool>,
    ) -> Probe {
        let addrs = if primary {
            &self.primary_addrs
        } else {
            &self.secondary_addrs
        }
        .clone();
        let n = addrs.len();
        if n == 0 {
            return reqs;
        }
        for j in 0..n {
            let k = (j + start) % n;
            if skip_start && k == start {
                continue;
            }
            let Some(s) = self.statuses.get_mut(&addrs[k]) else {
                continue;
            };
            if s.required_probe_count(
                public.get(&addrs[k]).copied().unwrap_or(false),
                now,
                self.timing,
            ) == 0
            {
                continue;
            }
            reqs.push(Request {
                addr: addrs[k].clone(),
                send_dial_data: true,
            });
            if reqs.len() >= MAX_ADDRS_PER_REQUEST {
                break;
            }
        }
        reqs
    }

    /// Count a probe as in progress for its first address.
    pub(crate) fn mark_probe_in_progress(&mut self, reqs: &Probe) {
        let Some(first) = reqs.first() else {
            return;
        };
        *self
            .in_progress_probes
            .entry(first.addr.clone())
            .or_default() += 1;
        self.in_progress_probes_total += 1;
    }

    /// Number of probes currently in progress.
    #[allow(dead_code)]
    pub(crate) fn in_progress_probes(&self) -> usize {
        self.in_progress_probes_total
    }

    /// Record the outcome of a probe.
    pub(crate) fn complete_probe(
        &mut self,
        reqs: &Probe,
        res: &Result<ReachabilityResult, crate::autonat_v2::AutoNatError>,
        now: Instant,
    ) {
        let Some(first) = reqs.first() else {
            return;
        };
        let first_key = first.addr.clone();
        if let Some(n) = self.in_progress_probes.get_mut(&first_key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.in_progress_probes.remove(&first_key);
            }
        }
        self.in_progress_probes_total = self.in_progress_probes_total.saturating_sub(1);
        let Ok(res) = res else {
            return;
        };
        // Only the first address collects a refusal: refused probes are cheap
        // for the server, no dial is made.
        if res.all_addrs_refused {
            if let Some(s) = self.statuses.get_mut(&first_key) {
                s.add_refusal(now);
            }
            return;
        }
        if res.addr != first_key
            && let Some(s) = self.statuses.get_mut(&first_key)
        {
            s.add_refusal(now);
        }
        if let Some(s) = self.statuses.get_mut(&res.addr) {
            s.add_outcome(
                now,
                res.reachability,
                status::MAX_RECENT_DIALS_WINDOW,
                self.timing,
            );
        }
    }
}

/// The first two components, when they are `(ip4|ip6)(tcp|udp)`.
fn thin_waist_part(a: &Multiaddr) -> Option<Multiaddr> {
    let protos: Vec<Protocol<'_>> = a.iter().collect();
    if protos.len() < 2 {
        return None;
    }
    let ok0 = matches!(protos[0], Protocol::Ip4(_) | Protocol::Ip6(_));
    let ok1 = matches!(protos[1], Protocol::Tcp(_) | Protocol::Udp(_));
    if !ok0 || !ok1 {
        return None;
    }
    let mut out = Multiaddr::empty();
    out.push(protos[0].clone());
    out.push(protos[1].clone());
    Some(out)
}

/// Group by thin-waist prefix, sort each group by transport score, and link
/// every other member to the first.
///
/// The score is the sum over every component: quic-v1/tcp +1, webtransport
/// +2, webrtc-direct +4, ws/wss +8; an address that scores 0 (none of those
/// protocols) becomes `1 << 20`, i.e. last.
fn assign_primary_addrs(
    addrs: &[Multiaddr],
    statuses: &mut HashMap<Multiaddr, AddrStatus>,
    primary_addrs: &mut Vec<Multiaddr>,
    secondary_addrs: &mut Vec<Multiaddr>,
) {
    let mut groups: HashMap<Multiaddr, Vec<Multiaddr>> = HashMap::new();
    for a in addrs {
        if let Some(tw) = thin_waist_part(a) {
            groups.entry(tw).or_default().push(a.clone());
        }
    }
    for members in groups.values() {
        if members.len() <= 1 {
            continue;
        }
        let mut sorted = members.clone();
        sorted.sort_by_key(transport_score);
        let primary = sorted[0].clone();
        for a in &sorted[1..] {
            if let Some(s) = statuses.get_mut(a) {
                s.primary = Some(primary.clone());
            }
        }
    }
    primary_addrs.clear();
    secondary_addrs.clear();
    for a in addrs {
        if statuses.get(a).and_then(|s| s.primary.as_ref()).is_none() {
            primary_addrs.push(a.clone());
        } else {
            secondary_addrs.push(a.clone());
        }
    }
}

/// Transport score used to pick a group's primary.
fn transport_score(a: &Multiaddr) -> i64 {
    let mut score = 0i64;
    for p in a.iter() {
        match p {
            Protocol::QuicV1 | Protocol::Tcp(_) => score += 1,
            Protocol::WebTransport => score += 1 << 1,
            Protocol::WebRTCDirect => score += 1 << 2,
            Protocol::Ws(_) | Protocol::Wss(_) => score += 1 << 3,
            _ => {}
        }
    }
    if score == 0 { 1 << 20 } else { score }
}

/// Whether an address has an IP or DNS first component, i.e. whether a
/// public-address check can meaningfully evaluate it.
pub(crate) fn has_ip_or_dns_component(addr: &Multiaddr) -> bool {
    matches!(
        addr.iter().next(),
        Some(Protocol::Ip4(_))
            | Some(Protocol::Ip6(_))
            | Some(Protocol::Ip6zone(_))
            | Some(Protocol::Dns(_))
            | Some(Protocol::Dns4(_))
            | Some(Protocol::Dns6(_))
            | Some(Protocol::Dnsaddr(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use status::{MAX_CONSECUTIVE_REFUSALS, RECENT_PROBE_INTERVAL};

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn primary_assignment_matches_expected() {
        let addrs = vec![
            ma("/ip4/1.2.3.4/tcp/4001"),
            ma("/ip4/1.2.3.4/tcp/4001/ws"),
            ma("/ip4/1.2.3.4/udp/4001/quic-v1"),
        ];
        let mut statuses: HashMap<Multiaddr, AddrStatus> = addrs
            .iter()
            .map(|a| (a.clone(), AddrStatus::default()))
            .collect();
        let mut primary = Vec::new();
        let mut secondary = Vec::new();
        assign_primary_addrs(&addrs, &mut statuses, &mut primary, &mut secondary);
        // tcp scores 1, tcp/ws scores 9, udp/quic-v1 scores 1. The two groups
        // are ordered by their thin-waist prefix; within the tcp group the
        // plain tcp address is primary.
        assert!(primary.contains(&ma("/ip4/1.2.3.4/tcp/4001")));
        assert!(primary.contains(&ma("/ip4/1.2.3.4/udp/4001/quic-v1")));
        assert_eq!(secondary, vec![ma("/ip4/1.2.3.4/tcp/4001/ws")]);
        assert_eq!(
            statuses[&ma("/ip4/1.2.3.4/tcp/4001/ws")].primary,
            Some(ma("/ip4/1.2.3.4/tcp/4001"))
        );
    }

    #[test]
    fn probe_respects_in_progress_and_requests() {
        let a = ma("/ip4/1.2.3.4/tcp/4001");
        let b = ma("/ip4/1.2.3.4/udp/4001/quic-v1");
        let mut pm = ProbeManager::new(AutoNatV2Timing::default());
        pm.update_addrs(vec![a.clone(), b.clone()]);
        let now = Instant::now();
        let probe = pm.get_probe(now);
        assert!(!probe.is_empty());
        assert!(probe[0].send_dial_data);
        assert_eq!(probe.len(), 2);
        // The same first address keeps being picked until
        // `in_progress_probes[addr] >= required_probe_count(addr)`; a fresh
        // address requires `targetConfidence` (3) probes, so two in-progress
        // rounds leave it eligible.
        pm.mark_probe_in_progress(&probe);
        pm.mark_probe_in_progress(&probe);
        let next = pm.get_probe(now);
        assert_eq!(next[0].addr, a);
        pm.mark_probe_in_progress(&probe);
        let next = pm.get_probe(now);
        assert!(next.is_empty() || next[0].addr != a);
    }

    #[test]
    fn refusals_back_off_for_recent_probe_interval() {
        let a = ma("/ip4/1.2.3.4/tcp/4001");
        let now = Instant::now();
        let mut pm = ProbeManager::new(AutoNatV2Timing::default());
        pm.update_addrs(vec![a.clone()]);
        let probe = pm.get_probe(now);
        let refused = Ok(ReachabilityResult {
            addr: Multiaddr::empty(),
            idx: 0,
            reachability: Reachability::Unknown,
            all_addrs_refused: true,
        });
        for _ in 0..MAX_CONSECUTIVE_REFUSALS {
            pm.mark_probe_in_progress(&probe);
            pm.complete_probe(&probe, &refused, now);
        }
        // After the refusal limit, the address is left alone.
        assert!(pm.get_probe(now).is_empty());
        // And probed again after the recent-probe interval.
        assert!(
            !pm.get_probe(now + RECENT_PROBE_INTERVAL + std::time::Duration::from_secs(1))
                .is_empty()
        );
    }
}
