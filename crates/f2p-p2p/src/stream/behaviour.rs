//! The `NetworkBehaviour` half: connection bookkeeping and outbound dispatch.

use libp2p::{
    PeerId,
    core::{Endpoint, Multiaddr},
    swarm::{
        ConnectionDenied, ConnectionId, NetworkBehaviour, NotifyHandler, StreamProtocol, THandler,
        THandlerInEvent, THandlerOutEvent, ToSwarm,
        behaviour::{ConnectionClosed, ConnectionEstablished, FromSwarm},
    },
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    error::{Error, Result},
    stream::{
        INBOUND_QUEUE, InboundStream, Stream,
        handler::{Handler, InEvent, OutEvent, Reply},
        inbound::InboundStreams,
        shared::Shared,
    },
};

/// The `NetworkBehaviour` half: connection bookkeeping and outbound dispatch.
///
/// Public because the derived `NetworkBehaviour` on [`crate::behaviour::Behaviour`]
/// exposes it as a field; the module itself is private, so it is not part of the
/// documented surface.
pub struct RawStreams {
    pub(crate) shared: Arc<Mutex<Shared>>,
    /// Live connections with their relay-ness, read via
    /// `ConnectedPoint::is_relayed()`.
    pub(crate) conns: HashMap<ConnectionId, (PeerId, bool)>,
    /// The address each connection was observed at. Kept per connection
    /// because a peer can be reached on several at once, and the AutoNAT
    /// service answers with the one the request actually arrived on.
    pub(crate) remote_addrs: HashMap<ConnectionId, Multiaddr>,
    /// The local address of each connection.
    pub(crate) local_addrs: HashMap<ConnectionId, Multiaddr>,
    /// Outbound opens waiting for a matching connection.
    pub(crate) pending: VecDeque<PendingOpen>,
    /// The node's resource manager, so an inbound substream is charged to the
    /// peer scope before it reaches a handler. `None` means unbounded (the
    /// behaviour is also built in tests that do not run a resource manager).
    pub(crate) rcmgr: Option<std::sync::Arc<crate::rcmgr::ResourceManager>>,
}

pub(crate) struct PendingOpen {
    pub(crate) peer: PeerId,
    pub(crate) protocol: StreamProtocol,
    pub(crate) direct_only: bool,
    pub(crate) timeout: std::time::Duration,
    pub(crate) reply: Reply,
}

impl Default for RawStreams {
    fn default() -> Self {
        Self::new()
    }
}

impl RawStreams {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                inbound: HashMap::new(),
                generations: HashMap::new(),
                next_generation: 0,
                counts: Arc::new(Mutex::new(HashMap::new())),
                rcmgr: None,
                command_tx: None,
            })),
            conns: HashMap::new(),
            remote_addrs: HashMap::new(),
            local_addrs: HashMap::new(),
            pending: VecDeque::new(),
            rcmgr: None,
        }
    }

    /// Installs the node's resource manager. Called by
    /// [`crate::behaviour::Behaviour::new`].
    ///
    /// Stored twice: on the behaviour for the inbound path it already had, and
    /// in [`Shared`] so each connection handler can charge an **outbound**
    /// stream the moment it is negotiated.
    pub(crate) fn set_rcmgr(&mut self, rcmgr: std::sync::Arc<crate::rcmgr::ResourceManager>) {
        self.rcmgr = Some(rcmgr.clone());
        Shared::lock(&self.shared).rcmgr = Some(rcmgr);
    }

    /// The conn-manager view of open streams, shared with every [`Stream`].
    pub(crate) fn stream_counts(&self) -> Arc<Mutex<HashMap<ConnectionId, usize>>> {
        Shared::lock(&self.shared).counts.clone()
    }

    /// Gives every [`Stream`] a way to ask the actor for its connection's
    /// facts.
    pub(crate) fn set_command_tx(
        &mut self,
        tx: tokio::sync::mpsc::Sender<crate::command::Command>,
    ) {
        Shared::lock(&self.shared).command_tx = Some(tx);
    }

    /// Register a handler, replacing an existing handler for the same protocol
    /// rather than failing.
    pub(crate) fn accept(&mut self, protocol: StreamProtocol) -> InboundStreams {
        let mut shared = Shared::lock(&self.shared);
        shared.inbound.retain(|_, tx| !tx.is_closed());
        let (tx, rx) = mpsc::channel(INBOUND_QUEUE);
        shared.inbound.insert(protocol.clone(), tx);
        let generation = shared.next_generation;
        shared.next_generation += 1;
        shared.generations.insert(protocol.clone(), generation);
        InboundStreams {
            rx,
            shared: self.shared.clone(),
            protocol,
            generation,
        }
    }

    /// Dispatch an open onto an existing connection. The dial that
    /// [`crate::Node::new_stream_with`] performs first is done before this is
    /// reached.
    pub(crate) fn request_open(
        &mut self,
        peer: PeerId,
        protocol: StreamProtocol,
        direct_only: bool,
        timeout: std::time::Duration,
        reply: oneshot::Sender<Result<Stream>>,
    ) {
        self.pending.push_back(PendingOpen {
            peer,
            protocol,
            direct_only,
            timeout,
            reply: Reply::new(reply),
        });
    }
}

impl Drop for RawStreams {
    /// Pending opens are answered on shutdown; `Reply::drop` turns each into
    /// `NoConnection`, which is also what a caller should see for an open that
    /// never found a connection.
    fn drop(&mut self) {
        self.pending.clear();
    }
}

impl NetworkBehaviour for RawStreams {
    type ConnectionHandler = Handler;
    type ToSwarm = OutEvent;

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _local_addr: &Multiaddr,
        _remote_addr: &Multiaddr,
    ) -> std::result::Result<THandler<Self>, ConnectionDenied> {
        Ok(Handler::new(self.shared.clone(), connection_id, peer))
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _addr: &Multiaddr,
        _role_override: Endpoint,
        _port_use: libp2p::core::transport::PortUse,
    ) -> std::result::Result<THandler<Self>, ConnectionDenied> {
        Ok(Handler::new(self.shared.clone(), connection_id, peer))
    }

    fn on_swarm_event(&mut self, event: FromSwarm<'_>) {
        match event {
            FromSwarm::ConnectionEstablished(ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                ..
            }) => {
                self.conns
                    .insert(connection_id, (peer_id, endpoint.is_relayed()));
                self.remote_addrs
                    .insert(connection_id, endpoint.get_remote_address().clone());
                if let libp2p::core::ConnectedPoint::Listener { local_addr, .. } = endpoint {
                    self.local_addrs.insert(connection_id, local_addr.clone());
                }
            }
            FromSwarm::ConnectionClosed(ConnectionClosed { connection_id, .. }) => {
                self.conns.remove(&connection_id);
                self.remote_addrs.remove(&connection_id);
                self.local_addrs.remove(&connection_id);
            }
            _ => {}
        }
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        match event {
            OutEvent::Inbound { protocol, stream } => {
                // Accept the substream, ask the resource manager for a
                // stream scope, and reset with `StreamResourceLimitExceeded`
                // when it refuses.
                //
                // The scope is kept on the `InboundStream` so dropping the
                // stream returns the slot, which is `Done()`.
                let scope = match self.rcmgr.as_ref() {
                    Some(rcmgr) => {
                        match rcmgr.open_stream(peer_id, crate::rcmgr::Direction::Inbound) {
                            Ok(scope) => Some(scope),
                            Err(reason) => {
                                tracing::debug!(
                                    %protocol,
                                    peer = %crate::short_peer_id(&peer_id),
                                    %reason,
                                    "resetting inbound stream: resource limit exceeded"
                                );
                                drop(stream);
                                return;
                            }
                        }
                    }
                    None => None,
                };
                // Fail closed: the relay flag decides whether a limited
                // (relayed) connection may carry the stream, so a connection we
                // somehow do not know about must be reported as relayed rather
                // than direct.
                let relayed = self
                    .conns
                    .get(&connection_id)
                    .map(|(_, relayed)| *relayed)
                    .unwrap_or(true);
                // The peer's remote address. For an inbound connection that
                // is the peer's source address, which the AutoNAT service
                // dials back to prove reachability; for a relayed one it is
                // the bare `/p2p/<peer>` the relay reports, which the
                // service's `skip_dial` refuses anyway.
                let observed_addr = self
                    .remote_addrs
                    .get(&connection_id)
                    .cloned()
                    .unwrap_or_else(Multiaddr::empty);
                let local_addr = self
                    .local_addrs
                    .get(&connection_id)
                    .cloned()
                    .unwrap_or_else(Multiaddr::empty);
                let (counts, command_tx) = {
                    let shared = Shared::lock(&self.shared);
                    (shared.counts.clone(), shared.command_tx.clone())
                };
                let stream = Stream::new(stream, counts, connection_id, peer_id, None, command_tx);
                let mut shared = Shared::lock(&self.shared);
                match shared.inbound.get_mut(&protocol) {
                    // The stream is handed to the handler consumer without
                    // blocking the swarm loop. A full queue means the caller
                    // is not consuming, and the stream is reset by being
                    // dropped.
                    Some(tx) => {
                        if let Err(mpsc::error::TrySendError::Full(_)) =
                            tx.try_send(InboundStream {
                                peer: peer_id,
                                relayed,
                                observed_addr,
                                local_addr,
                                stream,
                                _scope: scope,
                            })
                        {
                            tracing::debug!(
                                %protocol,
                                peer = %crate::short_peer_id(&peer_id),
                                "dropping inbound stream: the handler queue is full"
                            );
                        }
                    }
                    None => {
                        tracing::debug!(%protocol, "dropping inbound stream: no handler registered");
                    }
                }
            }
        }
    }

    fn poll(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        while let Some(req) = self.pending.pop_front() {
            // Prefer a direct connection even when `direct_only` is off: a
            // stream goes to whichever connection the swarm prefers, and for a
            // peer that has both a circuit and a direct connection the direct
            // one is the only sane choice for signalling (a relayed selection
            // would add a hop for no reason).
            let conn = self
                .conns
                .iter()
                .find(|(_, (p, relayed))| *p == req.peer && !*relayed)
                .or_else(|| {
                    if req.direct_only {
                        None
                    } else {
                        self.conns.iter().find(|(_, (p, _))| *p == req.peer)
                    }
                })
                .map(|(id, _)| *id);
            let Some(conn_id) = conn else {
                // No usable connection (or it went away between request and
                // dispatch).
                req.reply.send(Err(Error::NoConnection));
                continue;
            };
            return Poll::Ready(ToSwarm::NotifyHandler {
                peer_id: req.peer,
                handler: NotifyHandler::One(conn_id),
                event: InEvent {
                    protocol: req.protocol,
                    timeout: req.timeout,
                    reply: req.reply,
                },
            });
        }
        Poll::Pending
    }
}
