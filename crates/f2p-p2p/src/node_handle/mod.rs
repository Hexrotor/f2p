//! The handle the caller holds. Every method is a plain `async fn` that speaks
//! to the actor task; no `Swarm`, `SwarmEvent`, `Poll` or `Pin` leaks out.

use std::time::Duration;

use libp2p::{Multiaddr, PeerId};
use tokio::sync::{mpsc, watch};

use crate::{
    command::Command,
    error::{Error, Result},
    peer_info::PeerInfo,
};

pub(crate) use crate::command::LookupOutcome;

mod dht;

/// The default stream-negotiation timeout: when the caller's context carries no
/// deadline, stream opening wraps it in this timeout.
pub(crate) const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a stream may ride a circuit relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayPolicy {
    /// Refuse relayed connections. This is the default: a stream open without
    /// an explicit allowance does not select a limited (relayed) connection.
    Direct,
    /// Accept any connection to the peer, relayed or not; a stream may ride a
    /// circuit.
    Any,
}

#[derive(Clone)]
pub struct Node {
    pub(crate) tx: mpsc::Sender<Command>,
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) local_peer_id: PeerId,
    /// The host's identity key. It stays here so [`Node::sign`] can use it;
    /// the private half is never exposed through the API.
    pub(crate) keypair: libp2p::identity::Keypair,
    /// Node-scoped transport byte counters, present with
    /// [`crate::NodeBuilder::enable_bandwidth_reporting`].
    pub(crate) bandwidth: Option<std::sync::Arc<crate::traffic::TrafficCounters>>,
    /// Bound on [`Node::connect`]. Dialling is bounded here rather than by a
    /// caller context, so a dial the swarm never reports on cannot hang the
    /// caller.
    pub(crate) dial_timeout: Duration,
    /// The per-nonce dial-back queues. The client request path and the
    /// `/libp2p/autonat/2/dial-back` handler share this map, and both live
    /// outside the actor, so it is an `Arc` on the handle.
    pub(crate) dial_back_queues: Option<crate::autonat_v2::DialBackQueues>,
    /// The AutoNAT state: the server set, the per-peer throttle and
    /// reachability. The service runs on the host side, so the handle is the
    /// natural owner.
    pub(crate) autonat_v2: Option<std::sync::Arc<crate::autonat_v2::AutoNat>>,
    /// The AutoNAT server, stored so `close` can shut its rate limiter down.
    /// The slot exists only with `enable_autonat_v2()`; the builder fills it
    /// right after creating the server.
    pub(crate) autonat_server:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::autonat_v2::server::Server>>>>,
    /// The reachability tracker's input channel, installed by the builder.
    /// The slot is shared between the builder and the actor's `State`.
    pub(crate) tracker:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::autonat_v2::TrackerHandle>>>>,
    /// The actor task's handle. `close` shuts the network down synchronously,
    /// so a caller that returns from `close` knows the swarm is gone. Awaiting
    /// the join here is the same barrier.
    pub(crate) actor: std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Node {
    /// Entry point for constructing a node from options.
    pub fn builder() -> crate::builder::NodeBuilder {
        crate::builder::NodeBuilder::new()
    }

    /// The host's peer ID.
    pub fn peer_id(&self) -> PeerId {
        self.local_peer_id
    }

    /// Sign `msg` with the host's identity key.
    ///
    /// The signature encoding follows the key type; for the default ed25519
    /// identity that is the 64-byte raw signature. The private key is never
    /// exposed, and `Node` is `Clone`, so this is the only way a handle can
    /// speak for the host's identity.
    pub fn sign(&self, msg: &[u8]) -> crate::Result<Vec<u8>> {
        self.keypair
            .sign(msg)
            .map_err(|e| crate::Error::Signing(e.to_string()))
    }

    /// The public half of the host's identity key, for verifying [`Self::sign`]
    /// output and building a signed identity record.
    pub fn public_key(&self) -> libp2p::identity::PublicKey {
        self.keypair.public()
    }

    /// The node's transport bandwidth totals.
    ///
    /// Requires [`crate::NodeBuilder::enable_bandwidth_reporting`]; otherwise
    /// both totals are zero. The counter covers the transports: every yamux
    /// socket read/write (including keep-alive PINGs) and every QUIC
    /// connection's UDP payload (QUIC headers included). The two layers are
    /// not identical and neither is IP-wire bytes — use it for trends and
    /// diagnostics. Per-peer breakdown is not available.
    pub fn bandwidth(&self) -> crate::BandwidthTotals {
        self.bandwidth
            .as_ref()
            .map(|c| c.snapshot())
            .unwrap_or_default()
    }

    /// The currently bound listen addresses.
    pub async fn listen_addrs(&self) -> Result<Vec<Multiaddr>> {
        self.send(|reply| Command::ListenAddrs { reply }).await
    }

    /// The **advertised** addresses — listen addresses plus the confirmed
    /// external ones (operator supplied, UPnP mappings, and NAT64/observed
    /// translations).
    ///
    /// The distinction matters wherever the advertised set is consulted rather
    /// than the resolve-able listener set, e.g. AutoNAT's own-IP check.
    pub async fn host_addrs(&self) -> Result<Vec<Multiaddr>> {
        self.send(|reply| Command::HostAddrs { reply }).await
    }

    /// The addresses grouped by AutoNATv2's verdict — reachable, unreachable,
    /// unknown.
    ///
    /// Requires `enable_autonat_v2()`; without it every set is empty, matching
    /// a node with no reachability tracker.
    pub async fn confirmed_addrs(
        &self,
    ) -> Result<(Vec<Multiaddr>, Vec<Multiaddr>, Vec<Multiaddr>)> {
        self.send(|reply| Command::ConfirmedAddrs { reply }).await
    }

    /// Ask a randomly chosen, unthrottled AutoNATv2 server to verify one of
    /// `reqs`' addresses and dial it back.
    ///
    /// The error variants mirror the protocol's: no server in the peer set
    /// (`ErrNoPeers`), every requested address private (`ErrPrivateAddrs`), or
    /// the server exchange itself failed, wrapped with the reachability-check
    /// context.
    pub async fn get_reachability(
        &self,
        reqs: Vec<crate::autonat_v2::Request>,
    ) -> Result<crate::autonat_v2::ReachabilityResult> {
        let Some(autonat) = self.autonat_v2.clone() else {
            return Err(Error::Transport("autonatv2 is not enabled".into()));
        };
        // Reachability runs on the host, not the swarm: the call is a plain
        // async method here, so no command round trip is involved.
        autonat
            .get_reachability(self, reqs)
            .await
            .map_err(crate::autonat_v2::AutoNatError::into_public)
    }

    /// The dial-back queues, shared with the `/libp2p/autonat/2/dial-back`
    /// handler. Panics only if called without AutoNATv2, which no internal
    /// caller does.
    pub(crate) fn dial_back_queues(&self) -> crate::autonat_v2::DialBackQueues {
        self.dial_back_queues
            .clone()
            .expect("autonatv2 dial-back queues exist only when the option is on")
    }

    /// Installs the reachability tracker handle (called by the builder).
    pub(crate) async fn set_tracker(&self, tracker: crate::autonat_v2::TrackerHandle) {
        *self.tracker.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(std::sync::Arc::new(tracker));
        // The tracker runs one address sync right after installation, so it
        // sees the listen set even when every listener predates it.
        let _ = self.tx.send(Command::SyncAddrs).await;
    }

    /// Reserve a slot on a circuit relay, i.e. the relay reservation step
    /// expressed directly.
    ///
    /// `relay` is the relay's full address **including** `/p2p/<peer>`, e.g.
    /// `/ip4/1.2.3.4/tcp/4001/p2p/12D3...`; `/p2p-circuit` is appended. The
    /// peer component is what the relay client transport reads as the relay's
    /// identity, so it must not be stripped.
    ///
    /// The equivalent is `Swarm::listen_on` with a circuit address, which is
    /// what this sends. The autorelay subsystem does the same after dialling a
    /// candidate, and publishes the resulting `/p2p-circuit` address.
    pub async fn listen_on_relay(&self, relay: &Multiaddr) -> Result<()> {
        let circuit: Multiaddr = format!("{relay}/p2p-circuit")
            .parse()
            .map_err(|e: libp2p::multiaddr::Error| Error::InvalidMultiaddr(e.to_string()))?;
        self.listen_on(&circuit).await
    }

    /// Open a transport listener on `addr`.
    ///
    /// The listener runs asynchronously; normal address failures are reported
    /// through the swarm's `ListenerClosed` event. An invalid address or a
    /// relay-circuit setup error is returned here.
    pub async fn listen_on(&self, addr: &Multiaddr) -> Result<()> {
        self.send(|reply| Command::Listen {
            addr: addr.clone(),
            reply,
        })
        .await?
    }

    /// Connect to a peer, bounded by the node's dial timeout.
    ///
    /// An empty `PeerInfo` has its addresses filled in from the peerstore, so
    /// a peer already known to the node can be dialled by id alone.
    pub async fn connect(&self, info: &PeerInfo) -> Result<()> {
        self.connect_with_deadline(info, self.dial_timeout).await
    }

    /// `connect`, bounded by an explicit deadline instead of `dial_timeout`.
    ///
    /// There is no fixed dial budget otherwise: a lookup's follow-up phase
    /// inherits whatever remains of the caller's deadline — up to 30 s for a
    /// `find_peer` whose caller asked for that long. A cold dial to a NAT'd or
    /// relayed peer routinely takes longer than the 5 s `dial_timeout`, and
    /// cutting it there reports not-found for a lookup that would have
    /// completed.
    pub async fn connect_with_deadline(&self, info: &PeerInfo, budget: Duration) -> Result<()> {
        let mut addrs = info.addrs.clone();
        if addrs.is_empty() {
            addrs = self.peer_addrs(info.peer_id).await?;
        }
        if addrs.is_empty() {
            return Err(Error::Transport("no addresses to dial".into()));
        }
        let dial = self.send(|reply| Command::Dial {
            peer: info.peer_id,
            addrs,
            reply,
        });
        match tokio::time::timeout(budget, dial).await {
            Ok(res) => res?,
            // The dial is bounded by the caller's deadline. Without a bound
            // here a dial whose outcome the swarm never reports would hang the
            // caller forever. The dial itself keeps running — only the reply is
            // dropped, matching the behaviour on context expiry.
            Err(_) => {
                let _ = self
                    .tx
                    .send(Command::AbandonDial { peer: info.peer_id })
                    .await;
                Err(Error::Timeout)
            }
        }
    }

    /// Record a peer's addresses from outside the DHT (bootstrap, dnsaddr).
    ///
    /// This does not put the peer into the routing table: a peer is admitted
    /// only after the `peer_found` FIND_NODE probe succeeds, and so is this.
    /// The peer shows up in [`Node::routing_table_peers`] once that probe
    /// answers. Every peer added here is also a bootstrap seed that is
    /// redialled whenever the table is empty, and is excluded from automatic
    /// AutoRelay candidate intake unless [`Node::add_relay_seed`] is called
    /// for it explicitly.
    pub async fn add_address(&self, info: &PeerInfo) -> Result<()> {
        self.send(|reply| Command::AddAddress {
            info: info.clone(),
            reply,
        })
        .await?
    }

    /// The same peerstore write as [`Node::add_address`], with a per-address
    /// expiry.
    ///
    /// Once `ttl` elapses the address is invisible to [`Node::peer_addrs`] and
    /// to dialling; a connection that already exists is **not** affected. Use
    /// [`crate::TEMP_ADDR_TTL`] (2 minutes) for discovery seeds and
    /// [`crate::RECENTLY_CONNECTED_ADDR_TTL`] (15 minutes) for a peer we
    /// recently talked to.
    pub async fn add_address_with_ttl(&self, info: &PeerInfo, ttl: Duration) -> Result<()> {
        self.send(|reply| Command::AddAddressWithTtl {
            info: info.clone(),
            ttl,
            reply,
        })
        .await?
    }

    /// Record a peer as an explicit AutoRelay seed candidate in addition to
    /// its peerstore addresses. Use this for operator-configured relay peers,
    /// not for DHT bootstrap addresses. Requires AutoRelay to be enabled and
    /// at least one direct address; rejections are reported as
    /// [`RelaySeedError`](crate::RelaySeedError).
    pub async fn add_relay_seed(&self, info: &PeerInfo) -> Result<()> {
        self.send(|reply| Command::AddRelaySeed {
            info: info.clone(),
            ttl: None,
            reply,
        })
        .await?
    }

    /// The same as [`Node::add_relay_seed`], with an expiry on the seed and
    /// its addresses.
    pub async fn add_relay_seed_with_ttl(&self, info: &PeerInfo, ttl: Duration) -> Result<()> {
        self.send(|reply| Command::AddRelaySeed {
            info: info.clone(),
            ttl: Some(ttl),
            reply,
        })
        .await?
    }

    /// The currently connected peers.
    pub async fn connected_peers(&self) -> Result<Vec<PeerId>> {
        self.send(|reply| Command::ConnectedPeers { reply }).await
    }

    /// Every live connection, across all peers.
    ///
    /// The connection list has no defined order at the source. This sorts by
    /// `opened`, then `remote_addr`, then `local_addr`, so the answer is stable
    /// even for two connections established in the same millisecond.
    pub async fn conns(&self) -> Result<Vec<crate::ConnInfo>> {
        self.send(|reply| Command::Conns { reply }).await
    }

    /// The peer's live connections, in the same order as [`Node::conns`].
    ///
    /// An empty vector means no connection. This is the call to use when the
    /// question is per connection — "is there a direct path to this peer",
    /// "what transport is it on" — since the two peer-level booleans
    /// ([`Node::is_connected`], [`Node::is_relay_connection`]) collapse several
    /// connections into one answer.
    pub async fn conns_to_peer(&self, peer: PeerId) -> Result<Vec<crate::ConnInfo>> {
        self.send(|reply| Command::ConnsToPeer { peer, reply })
            .await
    }

    /// The addresses currently held for the peer.
    pub async fn peer_addrs(&self, peer: PeerId) -> Result<Vec<Multiaddr>> {
        self.send(|reply| Command::PeerAddrs { peer, reply }).await
    }

    /// Forget every address held for the peer, keeping its id and metadata.
    ///
    /// A common use is clearing the peerstore for a peer before writing a
    /// single circuit address so that no direct address survives to shortcut
    /// the relay dial.
    pub async fn clear_peer_addrs(&self, peer: PeerId) -> Result<()> {
        self.send(|reply| Command::ClearPeerAddrs { peer, reply })
            .await
    }

    /// Drop every dial-backoff entry for the peer, on every address.
    ///
    /// The node maintains its own dial backoff (`crate::backoff`) because the
    /// swarm has no equivalent. This deliberately does **not** touch the
    /// routing table: it clears a timer and nothing else.
    pub async fn clear_backoff(&self, peer: PeerId) -> Result<()> {
        self.send(|reply| Command::ClearBackoff { peer, reply })
            .await
    }

    /// Tag a peer with a weight.
    ///
    /// Tags feed the trim ordering by *value*: a peer with a low or negative
    /// total is trimmed first. A tag on its own is **not** protection; use
    /// [`Node::protect_peer`] for that, which is what the DHT (its two closest
    /// buckets) and AutoRelay (its relays) actually use.
    pub async fn tag_peer(&self, peer: PeerId, tag: impl Into<String>, weight: i32) -> Result<()> {
        self.send(|reply| Command::TagPeer {
            peer,
            tag: tag.into(),
            weight,
            reply,
        })
        .await
    }

    /// Remove one tag from a peer.
    pub async fn untag_peer(&self, peer: PeerId, tag: impl Into<String>) -> Result<()> {
        self.send(|reply| Command::UntagPeer {
            peer,
            tag: tag.into(),
            reply,
        })
        .await
    }

    /// Protect a peer from trimming.
    ///
    /// A protected peer is never trimmed, regardless of its tag value. The kad
    /// DHT protects peers in its two closest buckets, and AutoRelay protects
    /// its relays.
    pub async fn protect_peer(&self, peer: PeerId, tag: impl Into<String>) -> Result<()> {
        self.send(|reply| Command::ProtectPeer {
            peer,
            tag: tag.into(),
            reply,
        })
        .await
    }

    /// Release one protection tag from a peer.
    pub async fn unprotect_peer(&self, peer: PeerId, tag: impl Into<String>) -> Result<()> {
        self.send(|reply| Command::UnprotectPeer {
            peer,
            tag: tag.into(),
            reply,
        })
        .await
    }

    /// Whether the peer's connectedness is `Connected`, i.e. it has at least
    /// one non-relayed connection.
    pub async fn is_connected(&self, peer: PeerId) -> Result<bool> {
        self.send(|reply| Command::IsConnected { peer, reply })
            .await
    }

    /// Close every connection to the peer.
    pub async fn disconnect(&self, peer: PeerId) -> Result<()> {
        self.send(|reply| Command::DisconnectPeer { peer, reply })
            .await
    }

    /// True when every connection to `peer` goes through a circuit relay, i.e.
    /// every connection is `Limited`. Zero connections is `false`.
    pub async fn is_relay_connection(&self, peer: PeerId) -> Result<bool> {
        self.send(|reply| Command::IsRelayConnection { peer, reply })
            .await
    }

    /// Register an inbound handler for `protocol` and return its queue.
    ///
    /// Dropping the returned [`crate::InboundStreams`] unregisters the
    /// protocol, which is also why this returns a value instead of taking a
    /// callback: the queue *is* the handler loop.
    pub async fn set_stream_handler(&self, protocol: &str) -> Result<crate::InboundStreams> {
        self.send(|reply| Command::SetStreamHandler {
            protocol: protocol.to_string(),
            reply,
        })
        .await?
    }

    /// Open a new outbound stream to `peer` for `protocol`.
    ///
    /// The call dials first unless a usable connection already exists, so a
    /// stream open succeeds whenever the peer is reachable from the peerstore.
    /// The default policy prefers a **direct** connection: a limited (relayed)
    /// connection is not selected.
    ///
    /// Use [`Node::new_stream_with`] with [`RelayPolicy::Any`] when the stream
    /// may ride a circuit.
    pub async fn new_stream(&self, peer: PeerId, protocol: &str) -> Result<crate::Stream> {
        self.new_stream_with(peer, protocol, RelayPolicy::Direct, NEGOTIATION_TIMEOUT)
            .await
    }

    /// Like [`Node::new_stream`] but chooses the relay policy and the
    /// negotiation deadline explicitly.
    ///
    /// A caller-provided deadline wins; otherwise the default negotiation
    /// timeout applies. The dial that precedes stream opening is bounded by
    /// `dial_timeout`, not by this deadline, so the two budgets sum.
    pub async fn new_stream_with(
        &self,
        peer: PeerId,
        protocol: &str,
        policy: RelayPolicy,
        timeout: Duration,
    ) -> Result<crate::Stream> {
        // Stream opening dials first if the peer is not usable, and that dial
        // treats a relayed connection as "not connected" unless the caller
        // allowed limited connections. So under `RelayPolicy::Direct` a
        // relay-only peer is dialled for a direct connection. A
        // `RelayPolicy::Any` open settles for the circuit.
        let usable = match policy {
            RelayPolicy::Direct => {
                self.is_connected(peer).await.unwrap_or(false)
                    && !self.is_relay_connection(peer).await.unwrap_or(true)
            }
            RelayPolicy::Any => self.is_connected(peer).await.unwrap_or(false),
        };
        if !usable {
            let mut info = PeerInfo::new(peer, Vec::new());
            info.addrs = self.peer_addrs(peer).await.unwrap_or_default();
            self.connect(&info).await?;
        }
        self.send(|reply| Command::NewStream {
            peer,
            protocol: protocol.to_string(),
            direct_only: policy == RelayPolicy::Direct,
            timeout,
            reply,
        })
        .await?
    }

    /// Shut the node down and wait for the actor task to exit.
    ///
    /// Takes `&self` rather than `self` so it can be called through an
    /// `Arc<Node>` from several tasks: a by-value close cannot be called
    /// through an `Arc`.
    pub async fn close(&self) {
        let _ = self.shutdown.send(true);
        let _ = self.tx.send(Command::Shutdown).await;
        // Cancel the tracker's background loop and **wait** for it. Without
        // the wait the tracker would keep dialling after `close` returned,
        // since it probes through [`Node::get_reachability`] rather than the
        // actor.
        let tracker = self
            .tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tracker) = tracker {
            tracker.close().await;
        }
        // Closing the AutoNAT service drops the server set, so an in-flight or
        // later `get_reachability` reports `ErrNoPeers` instead of dialling a
        // host that is going away.
        if let Some(an) = self.autonat_v2.as_ref() {
            an.close();
        }
        // The server's rate limiter stops accepting requests and drops its
        // state.
        if let Some(server) = self
            .autonat_server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            server.close();
        }
        // The actor is a single task. Await it so `close` returns with the
        // swarm actually gone. A second call finds no handle and returns
        // immediately.
        let actor = self.actor.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(actor) = actor {
            let _ = actor.await;
        }
    }

    pub(crate) async fn send<T>(
        &self,
        mk: impl FnOnce(tokio::sync::oneshot::Sender<T>) -> Command,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(mk(reply_tx))
            .await
            .map_err(|_| Error::Closed)?;
        reply_rx.await.map_err(|_| Error::Closed)
    }
}
