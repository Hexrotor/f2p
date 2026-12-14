//! AutoNATv2: the dial-request/dial-back protocol, the address-reachability
//! tracker, and the address-manager wiring, installed by the node builder.
//!
//! * [`client`] — the dial-request/dial-back protocol from the requesting
//!   side, reached through [`AutoNat::get_reachability`];
//! * [`server`] — the `/libp2p/autonat/2/dial-request` handler with its
//!   sliding-window rate limiter and amplification-attack prevention,
//!   dialling back through a **separate** swarm ([`dialer`]);
//! * [`tracker`] — the address-reachability tracker, which decides what to
//!   probe and folds the answers into reachable/unreachable/unknown sets;
//! * [`addrs`] — the address-manager half of `Node::addrs()` that the tracker
//!   feeds.
//!
//! [`probe`] is the probe state machine the tracker drives.

pub(crate) mod addrs;
pub(crate) mod client;
pub(crate) mod dialer;
pub(crate) mod probe;
pub(crate) mod proto;
pub(crate) mod server;
pub(crate) mod tracker;

pub(crate) use addrs as addrs_manager;
pub(crate) use client::DialBackQueues;
pub(crate) use tracker::{SharedConfirmed, TrackerHandle};

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use libp2p::{Multiaddr, PeerId};
use rand::RngExt;

/// Extension: AutoNATv2's local probing cadence.
///
/// These intervals are fixed values by default; the defaults below are the
/// expected cadence, so only an explicit override changes behaviour. None of
/// them affects the wire protocol — they only decide when this node probes its
/// own addresses.
#[derive(Debug, Clone, Copy)]
pub struct AutoNatV2Timing {
    /// Default interval between reachability refresh passes (5 min).
    pub reachability_refresh_interval: Duration,
    /// How long a refused address is left alone before it is probed again
    /// (10 min).
    pub recent_probe_interval: Duration,
    /// Interval for re-probing an address whose status is already confirmed
    /// (60 min).
    pub high_confidence_probe_interval: Duration,
}

impl Default for AutoNatV2Timing {
    fn default() -> Self {
        Self {
            reachability_refresh_interval: tracker::DEFAULT_REACHABILITY_REFRESH_INTERVAL,
            recent_probe_interval: probe::status::RECENT_PROBE_INTERVAL,
            high_confidence_probe_interval: probe::status::HIGH_CONFIDENCE_ADDR_PROBE_INTERVAL,
        }
    }
}

impl AutoNatV2Timing {
    /// Replaces zero durations with the defaults. A zero would reach
    /// `tokio::time::interval` and panic, so a zero means "option not passed".
    pub(crate) fn sanitized(self) -> Self {
        let default = Self::default();
        Self {
            reachability_refresh_interval: if self.reachability_refresh_interval.is_zero() {
                default.reachability_refresh_interval
            } else {
                self.reachability_refresh_interval
            },
            recent_probe_interval: if self.recent_probe_interval.is_zero() {
                default.recent_probe_interval
            } else {
                self.recent_probe_interval
            },
            high_confidence_probe_interval: if self.high_confidence_probe_interval.is_zero() {
                default.high_confidence_probe_interval
            } else {
                self.high_confidence_probe_interval
            },
        }
    }
}

/// Serve `/libp2p/autonat/2/dial-back` from the main host: the client side of
/// the protocol must answer the server's dial-backs.
pub(crate) fn spawn_dial_back_handler(node: crate::Node, mut inbound: crate::InboundStreams) {
    tokio::spawn(async move {
        while let Some(s) = inbound.next().await {
            let node = node.clone();
            tokio::spawn(async move { client::handle_dial_back(node, s).await });
        }
    });
}

/// An empty confirmed-address slot: the reachable, unreachable and unknown
/// address vectors before the tracker's first pass.
pub(crate) fn new_confirmed_slot() -> SharedConfirmed {
    std::sync::Arc::new(std::sync::Mutex::new((Vec::new(), Vec::new(), Vec::new())))
}

/// Service name used for resource-manager scopes; this crate has no
/// per-service scope, so the constant is documentation.
#[allow(dead_code)]
pub(crate) const SERVICE_NAME: &str = "libp2p.autonatv2";
/// Protocol id for answering dial-backs.
pub(crate) const DIAL_BACK_PROTOCOL: &str = "/libp2p/autonat/2/dial-back";
/// Protocol id for issuing dial requests.
pub(crate) const DIAL_PROTOCOL: &str = "/libp2p/autonat/2/dial-request";

/// Deadline for one dial-request exchange.
pub(crate) const STREAM_TIMEOUT: Duration = Duration::from_secs(15);
/// Deadline for the read and the response write on a dial-back stream.
pub(crate) const DIAL_BACK_STREAM_TIMEOUT: Duration = Duration::from_secs(5);
/// Connection timeout when dialling back to the requesting peer.
pub(crate) const DIAL_BACK_DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum size of a dial-back message.
pub(crate) const DIAL_BACK_MAX_MSG_SIZE: usize = 1024;
/// Minimum handshake size in bytes, for amplification attack prevention.
pub(crate) const MIN_HANDSHAKE_SIZE_BYTES: usize = 30_000;
/// Maximum handshake size in bytes.
pub(crate) const MAX_HANDSHAKE_SIZE_BYTES: usize = 100_000;
/// Maximum number of addresses a single dial request may carry.
pub(crate) const MAX_PEER_ADDRESSES: usize = 50;
/// How long a server is throttled after being picked.
pub(crate) const DEFAULT_THROTTLE_PEER_DURATION: Duration = Duration::from_secs(2 * 60);
/// The delimited-reader cap both sides of the request exchange use.
pub(crate) const MAX_MSG_SIZE: usize = proto::MAX_MSG_SIZE;

/// One address to verify, and whether dial data should be sent for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub addr: Multiaddr,
    pub send_dial_data: bool,
}

/// Whether this node's addresses are known to be reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reachability {
    Unknown,
    Public,
    Private,
}

/// The result of one reachability check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachabilityResult {
    pub addr: Multiaddr,
    pub idx: usize,
    pub reachability: Reachability,
    /// The server refused to dial every address in the request.
    pub all_addrs_refused: bool,
}

/// Errors from the reachability path: no usable server, all addresses
/// private, cancellation, and wrapped client failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AutoNatError {
    NoPeers,
    PrivateAddrs,
    /// Cancellation, which the tracking client deliberately ignores when
    /// counting errors.
    Canceled,
    Client(String),
}

impl AutoNatError {
    /// Promote to the public [`crate::Error`] surface, keeping the two
    /// sentinel errors distinct so a caller can match them individually.
    pub(crate) fn into_public(self) -> crate::Error {
        match &self {
            Self::NoPeers => crate::Error::NoPeers,
            Self::PrivateAddrs => crate::Error::PrivateAddrs,
            // A wrapped failure is not a sentinel; `Transport` is the bucket
            // for it.
            Self::Canceled | Self::Client(_) => {
                crate::Error::Transport(crate::redact_peer_addrs(&self.to_string()))
            }
        }
    }
}

impl std::fmt::Display for AutoNatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPeers => write!(f, "no peers for autonat v2"),
            Self::PrivateAddrs => {
                write!(f, "private addresses cannot be verified with autonatv2")
            }
            Self::Canceled => write!(f, "context canceled"),
            Self::Client(e) => write!(f, "{e}"),
        }
    }
}

/// AutoNAT state that both the client path and the event-driven peer
/// bookkeeping touch: the server set and the per-peer throttle.
pub(crate) struct AutoNat {
    mx: Mutex<AutoNatState>,
    throttle_peer_duration: Duration,
}

struct AutoNatState {
    peers: PeersMap,
    throttle_peer: HashMap<PeerId, Instant>,
    /// A closed AutoNAT has no servers, so an in-flight `GetReachability`
    /// and any later call both fail with `ErrNoPeers`.
    closed: bool,
}

impl AutoNat {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            mx: Mutex::new(AutoNatState {
                peers: PeersMap::new(),
                throttle_peer: HashMap::new(),
                closed: false,
            }),
            throttle_peer_duration: DEFAULT_THROTTLE_PEER_DURATION,
        })
    }

    /// The peer stays in the set only while it is connected **and**
    /// advertises `DialProtocol`.
    pub(crate) fn update_peer(&self, peer: PeerId, supports_and_connected: bool) {
        let mut st = self.mx.lock().unwrap_or_else(|e| e.into_inner());
        if supports_and_connected {
            st.peers.put(peer);
        } else {
            st.peers.delete(peer);
        }
    }

    /// Pick a random unthrottled server, throttling it for
    /// `throttle_peer_duration` when returned.
    fn pick_server(&self) -> Result<PeerId, AutoNatError> {
        let mut st = self.mx.lock().unwrap_or_else(|e| e.into_inner());
        // After close no server remains.
        if st.closed {
            return Err(AutoNatError::NoPeers);
        }
        let now = Instant::now();
        let mut rng = rand::rng();
        // The order is materialised up front, but the loop returns at the
        // first unthrottled peer and never mutates the peer set, so this walk
        // is equivalent to a lazy shuffle.
        let order: Vec<PeerId> = st.peers.shuffled(&mut rng).collect();
        for p in order {
            if st.throttle_peer.get(&p).is_some_and(|t| *t > now) {
                continue;
            }
            st.throttle_peer
                .insert(p, Instant::now() + self.throttle_peer_duration);
            return Ok(p);
        }
        Err(AutoNatError::NoPeers)
    }

    /// Throttle sweep: entries whose deadline has passed are dropped.
    pub(crate) fn prune_throttle(&self) {
        let now = Instant::now();
        let mut st = self.mx.lock().unwrap_or_else(|e| e.into_inner());
        st.throttle_peer.retain(|_, t| *t >= now);
    }

    /// Close: the server set is dropped so a later `pickServer` reports
    /// `ErrNoPeers`. The tracker and handler teardown around it are owned
    /// elsewhere: the tracker by [`TrackerHandle`]'s `Drop`, the handlers by
    /// the actor's exit.
    pub(crate) fn close(&self) {
        let mut st = self.mx.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        st.peers = PeersMap::new();
        st.throttle_peer.clear();
    }

    /// Filter private addresses, pick a server, run the dial request, then
    /// restore the caller's index for the answer.
    pub(crate) async fn get_reachability(
        &self,
        node: &crate::Node,
        reqs: Vec<Request>,
    ) -> Result<ReachabilityResult, AutoNatError> {
        let mut filtered = Vec::with_capacity(reqs.len());
        for r in &reqs {
            if libp2p::autonat::v1::service::is_public_addr(&r.addr) {
                filtered.push(r.clone());
            } else {
                tracing::error!(address = %r.addr, "private address in reachability check");
            }
        }
        if filtered.is_empty() {
            return Err(AutoNatError::PrivateAddrs);
        }
        let p = self.pick_server()?;
        let mut res = client::get_reachability(node, p, &filtered)
            .await
            // The failure is wrapped as `reachability check with <peer>
            // failed: <cause>`.
            .map_err(|e| {
                AutoNatError::Client(format!(
                    "reachability check with {} failed: {e}",
                    crate::short_peer_id(&p)
                ))
            })?;
        for (i, r) in reqs.iter().enumerate() {
            if r.addr == res.addr {
                res.idx = i;
                break;
            }
        }
        Ok(res)
    }
}

/// Index map plus a vector with swap-remove, so iteration order is not map
/// order.
pub(crate) struct PeersMap {
    peer_idx: HashMap<PeerId, usize>,
    peers: Vec<PeerId>,
}

impl PeersMap {
    fn new() -> Self {
        Self {
            peer_idx: HashMap::new(),
            peers: Vec::new(),
        }
    }

    /// A random start, then a full cyclic pass.
    fn shuffled<'a>(&'a self, rng: &'a mut impl rand::Rng) -> impl Iterator<Item = PeerId> + 'a {
        let n = self.peers.len();
        let start = if n > 0 { rng.random_range(0..n) } else { 0 };
        (0..n).map(move |i| self.peers[(i + start) % n])
    }

    fn put(&mut self, id: PeerId) {
        if self.peer_idx.contains_key(&id) {
            return;
        }
        self.peers.push(id);
        self.peer_idx.insert(id, self.peers.len() - 1);
    }

    fn delete(&mut self, id: PeerId) {
        let Some(idx) = self.peer_idx.remove(&id) else {
            return;
        };
        let last = self.peers.len() - 1;
        self.peers.swap(idx, last);
        self.peers.pop();
        if let Some(moved) = self.peers.get(idx).copied() {
            self.peer_idx.insert(moved, idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_zero_falls_back_to_defaults() {
        let zero = AutoNatV2Timing {
            reachability_refresh_interval: Duration::ZERO,
            recent_probe_interval: Duration::ZERO,
            high_confidence_probe_interval: Duration::ZERO,
        }
        .sanitized();
        let default = AutoNatV2Timing::default();
        assert_eq!(
            zero.reachability_refresh_interval,
            default.reachability_refresh_interval
        );
        assert_eq!(zero.recent_probe_interval, default.recent_probe_interval);
        assert_eq!(
            zero.high_confidence_probe_interval,
            default.high_confidence_probe_interval
        );
    }

    #[test]
    fn peers_map_put_delete_matches_expected() {
        let a = PeerId::random();
        let b = PeerId::random();
        let c = PeerId::random();
        let mut m = PeersMap::new();
        m.put(a);
        m.put(b);
        m.put(a); // duplicate is a no-op
        assert_eq!(m.peers.len(), 2);
        m.delete(a);
        // swap-remove: last peer takes the deleted slot
        assert_eq!(m.peers, vec![b]);
        assert_eq!(m.peer_idx[&b], 0);
        m.delete(a); // deleting again is a no-op
        m.put(c);
        assert_eq!(m.peers.len(), 2);
    }

    #[test]
    fn private_addresses_are_refused() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let an = AutoNat::new();
            let node = crate::Node::builder().build().await.unwrap();
            let err = an
                .get_reachability(
                    &node,
                    vec![Request {
                        addr: "/ip4/192.168.0.1/udp/10/quic-v1".parse().unwrap(),
                        send_dial_data: true,
                    }],
                )
                .await
                .unwrap_err();
            assert_eq!(err, AutoNatError::PrivateAddrs);
            node.close().await;
        });
    }

    #[test]
    fn pick_server_throttles() {
        let an = AutoNat::new();
        let p = PeerId::random();
        an.update_peer(p, true);
        assert_eq!(an.pick_server().unwrap(), p);
        // Throttled for two minutes.
        assert_eq!(an.pick_server().unwrap_err(), AutoNatError::NoPeers);
        an.update_peer(p, false);
        assert_eq!(an.pick_server().unwrap_err(), AutoNatError::NoPeers);
    }

    #[test]
    fn public_errors_keep_public_sentinels() {
        // The two sentinel errors stay distinct on the public error type;
        // everything else is a wrapped failure and lands in `Transport`.
        assert!(matches!(
            AutoNatError::NoPeers.into_public(),
            crate::Error::NoPeers
        ));
        assert!(matches!(
            AutoNatError::PrivateAddrs.into_public(),
            crate::Error::PrivateAddrs
        ));
        assert!(matches!(
            AutoNatError::Client("x".into()).into_public(),
            crate::Error::Transport(_)
        ));
    }
}
