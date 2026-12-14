//! Command enum sent from the public async API into the owning actor task.
//!
//! Every public `async fn` on [`crate::Node`] builds one of these, ships it over
//! an mpsc channel, and awaits a oneshot reply. This is the seam that turns the
//! event-driven `Swarm` into a function-call style API.

use libp2p::{Multiaddr, PeerId};
use tokio::sync::oneshot;

use crate::{error::Result, peer_info::PeerInfo};

/// A completed closest-peers lookup.
///
/// `peers` are the k closest peers known to the lookup: those already heard
/// of, waiting to be queried, or already queried. `queried` and `waiting` are
/// the two live states the `find_peer` acceptance rule distinguishes.
///
/// `deadline_hit` means the caller's deadline expired before the lookup
/// converged. `GetClosestPeers` returns that error but still hands back the
/// partial peers, while `find_peer` ignores it and scans the same partial set.
pub(crate) struct LookupOutcome {
    pub peers: Vec<PeerInfo>,
    pub queried: Vec<PeerId>,
    pub waiting: Vec<PeerId>,
    pub deadline_hit: bool,
}

pub(crate) enum Command {
    Bootstrap {
        reply: oneshot::Sender<Result<()>>,
    },
    /// Refresh every k-bucket, waiting for a pass to complete.
    ///
    /// Unlike the non-blocking refresh that the node uses for its own periodic
    /// triggers, this one **waits** on the manager's channel instead of
    /// dropping when a pass is running, so the caller is guaranteed a full pass
    /// after this moment.
    RefreshRoutingTable {
        reply: oneshot::Sender<Result<()>>,
    },
    /// Refresh every CPL regardless of `cpl_refreshed_at`.
    ForceRefresh {
        reply: oneshot::Sender<Result<()>>,
    },
    /// Look up the local peer ID so that the k closest nodes learn our
    /// addresses. This is the mechanism that makes a freshly started node
    /// queryable: it introduces itself to exactly the nodes a client's
    /// FIND_PEER will visit.
    RefreshSelf {
        reply: oneshot::Sender<Result<()>>,
    },
    GetClosestPeers {
        key: Vec<u8>,
        /// The caller's budget for the whole lookup. A short deadline must
        /// shorten the lookup itself rather than merely abandon it: when this
        /// expires the actor asks kad to finish and reports the partial peer
        /// set. A hardcoded internal deadline made `find_peer(t, 10s)` lose
        /// every answer that arrived after it.
        timeout: std::time::Duration,
        /// Terminate the lookup the moment we are connected to this peer.
        /// Without it the lookup keeps running its full β-termination even
        /// though the answer is already in hand, which is pure added latency
        /// on every cold find.
        stop_peer: Option<PeerId>,
        /// Whether a completed lookup resets the CPL bucket's refresh clock.
        ///
        /// Closest-peers lookups and value searches do this, but `find_peer`
        /// does not: it does not reset the bucket. The lookup kinds share
        /// [`Command::GetClosestPeers`] here, so the caller says which one it
        /// is.
        reset_cpl: bool,
        /// Both the closest-peers result construction and `find_peer`'s
        /// "dialed peer during query" check read this.
        reply: oneshot::Sender<Result<LookupOutcome>>,
    },
    Dial {
        peer: PeerId,
        addrs: Vec<Multiaddr>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Drop a parked dial reply whose caller already gave up. The dial itself
    /// keeps running in the swarm even after the caller's context expires.
    AbandonDial {
        peer: PeerId,
    },
    /// Record an address learned from outside the DHT (bootstrap, dnsaddr).
    ///
    /// The addresses go to the peerstore only: nothing else is written, and
    /// the peer enters the routing table solely through `peer_found`'s lookup
    /// check. Every peer added here also becomes a bootstrap seed that
    /// the seeding pass redials while the table is empty, and is excluded
    /// from automatic AutoRelay candidate intake unless `AddRelaySeed` is
    /// called for it explicitly.
    AddAddress {
        info: PeerInfo,
        reply: oneshot::Sender<Result<()>>,
    },
    /// The same peerstore write as [`Command::AddAddress`], with a per-address
    /// expiry.
    AddAddressWithTtl {
        info: PeerInfo,
        ttl: std::time::Duration,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Record a peer as an explicit AutoRelay seed candidate.
    AddRelaySeed {
        info: PeerInfo,
        ttl: Option<std::time::Duration>,
        reply: oneshot::Sender<Result<()>>,
    },
    ListenAddrs {
        reply: oneshot::Sender<Vec<Multiaddr>>,
    },
    /// The **advertised** address set: listen addresses plus everything that
    /// was confirmed external (`Swarm::external_addresses`: operator-declared
    /// addresses and UPnP mappings).
    ///
    /// The AutoNAT service's dial policy compares candidate IPs against this,
    /// so it must include the NAT-mapped address and not just the bound
    /// interfaces.
    HostAddrs {
        reply: oneshot::Sender<Vec<Multiaddr>>,
    },
    /// The addresses grouped by AutoNATv2's verdict.
    ConfirmedAddrs {
        reply: oneshot::Sender<(Vec<Multiaddr>, Vec<Multiaddr>, Vec<Multiaddr>)>,
    },
    /// Force the reachability tracker to take in the current listen set.
    ///
    /// Listeners may have been opened before the tracker existed, so the
    /// tracker would otherwise never see them; the builder uses this right
    /// after installing the handle.
    SyncAddrs,
    /// `Swarm::listen_on`. With a `/p2p/<relay>/p2p-circuit` address this
    /// reserves a slot on that relay (the relay reservation step).
    Listen {
        addr: Multiaddr,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Peers the swarm currently has an open connection to.
    ConnectedPeers {
        reply: oneshot::Sender<Vec<PeerId>>,
    },
    /// Every live connection to every peer.
    Conns {
        reply: oneshot::Sender<Vec<crate::ConnInfo>>,
    },
    /// Every live connection to `peer`.
    ConnsToPeer {
        peer: PeerId,
        reply: oneshot::Sender<Vec<crate::ConnInfo>>,
    },
    /// The addresses the node has learned for `peer` from any source
    /// (routing table entries, identify, prior DHT lookups).
    ///
    /// The actor tracks these itself rather than reading them from a
    /// peerstore, which is not part of the public surface.
    PeerAddrs {
        peer: PeerId,
        reply: oneshot::Sender<Vec<Multiaddr>>,
    },
    /// Drop every address held for the peer, e.g. before writing a single
    /// circuit address so no direct address survives to shortcut the dial.
    ClearPeerAddrs {
        peer: PeerId,
        reply: oneshot::Sender<()>,
    },
    RoutingTablePeers {
        reply: oneshot::Sender<Vec<PeerId>>,
    },
    /// Number of k-buckets in the routing table, including empty buckets.
    RoutingTableBucketCount {
        reply: oneshot::Sender<usize>,
    },
    /// Clear the swarm backoff for a peer.
    ClearBackoff {
        peer: PeerId,
        reply: oneshot::Sender<()>,
    },
    /// Tag a peer with a weight.
    ///
    /// Tagged peers are exempt from connection trimming: the conn manager only
    /// closes untagged peers, lowest weight first.
    TagPeer {
        peer: PeerId,
        tag: String,
        weight: i32,
        reply: oneshot::Sender<()>,
    },
    /// Remove one tag from a peer.
    UntagPeer {
        peer: PeerId,
        tag: String,
        reply: oneshot::Sender<()>,
    },
    /// Never trim this peer, regardless of its tag value. The tag names the
    /// protection so it can be released later.
    ProtectPeer {
        peer: PeerId,
        tag: String,
        reply: oneshot::Sender<()>,
    },
    /// Release one protection tag from a peer.
    UnprotectPeer {
        peer: PeerId,
        tag: String,
        reply: oneshot::Sender<()>,
    },
    /// Whether the peer's connectedness is `Connected`.
    IsConnected {
        peer: PeerId,
        reply: oneshot::Sender<bool>,
    },
    /// Close every connection to `peer`.
    DisconnectPeer {
        peer: PeerId,
        reply: oneshot::Sender<()>,
    },
    /// Relay view of connectedness: true when every connection to the peer
    /// goes through a circuit relay.
    ///
    /// A connection is relayed exactly when the relay client transport carried
    /// it; the actor records `ConnectedPoint::is_relayed()` at establishment
    /// to answer this.
    IsRelayConnection {
        peer: PeerId,
        reply: oneshot::Sender<bool>,
    },
    /// Register a handler for `protocol` and return its inbound queue.
    /// Dropping the queue unregisters the handler.
    SetStreamHandler {
        protocol: String,
        reply: oneshot::Sender<Result<crate::InboundStreams>>,
    },
    /// Open a new outbound stream to `peer` for `protocol`. The dial is bounded
    /// by `timeout`; `direct_only` rejects a limited (relayed) connection.
    NewStream {
        peer: PeerId,
        protocol: String,
        direct_only: bool,
        timeout: std::time::Duration,
        reply: oneshot::Sender<Result<crate::Stream>>,
    },
    /// The connection facts for one stream. Answers `None` once the connection
    /// has closed; the stream itself may still be draining.
    ConnInfo {
        connection_id: libp2p::swarm::ConnectionId,
        reply: oneshot::Sender<Option<crate::ConnInfo>>,
    },
    Shutdown,
}
