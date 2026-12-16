//! The `ConnectionHandler` half: negotiates one substream per connection.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use libp2p::{
    PeerId, Stream as Libp2pStream,
    core::upgrade::{InboundUpgrade, OutboundUpgrade, UpgradeInfo},
    swarm::{
        ConnectionHandler, ConnectionHandlerEvent, StreamProtocol, SubstreamProtocol,
        handler::{DialUpgradeError, FullyNegotiatedOutbound},
    },
};
use tokio::sync::oneshot;

use crate::{
    error::{Error, Result},
    stream::{Stream, shared::Shared},
};

/// Raw substream upgrade: negotiate one of the registered protocols and hand
/// the stream over unchanged.
pub struct Upgrade {
    pub(crate) protocols: Vec<StreamProtocol>,
}

impl UpgradeInfo for Upgrade {
    type Info = StreamProtocol;
    type InfoIter = std::vec::IntoIter<StreamProtocol>;

    fn protocol_info(&self) -> Self::InfoIter {
        self.protocols.clone().into_iter()
    }
}

impl InboundUpgrade<Libp2pStream> for Upgrade {
    type Output = (Libp2pStream, StreamProtocol);
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<std::result::Result<Self::Output, Self::Error>>;

    fn upgrade_inbound(self, stream: Libp2pStream, info: Self::Info) -> Self::Future {
        std::future::ready(Ok((stream, info)))
    }
}

impl OutboundUpgrade<Libp2pStream> for Upgrade {
    type Output = (Libp2pStream, StreamProtocol);
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<std::result::Result<Self::Output, Self::Error>>;

    fn upgrade_outbound(self, stream: Libp2pStream, info: Self::Info) -> Self::Future {
        std::future::ready(Ok((stream, info)))
    }
}

/// The caller's one-shot reply, answered with `NoConnection` if it is dropped
/// unresolved.
///
/// Three paths drop an open request without producing a result: the swarm
/// discards a `NotifyHandler` aimed at a connection that closed in the
/// meantime, the handler is torn down while the request is queued or
/// negotiating, and the behaviour is dropped on shutdown. A bare sender would
/// surface all three as `Error::Closed`, which claims the node itself is gone;
/// `NoConnection` says what actually happened.
pub struct Reply(pub(crate) Option<oneshot::Sender<Result<Stream>>>);

impl Reply {
    pub(crate) fn new(sender: oneshot::Sender<Result<Stream>>) -> Self {
        Self(Some(sender))
    }

    pub(crate) fn send(mut self, value: Result<Stream>) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(value);
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(Err(Error::NoConnection));
        }
    }
}

/// What the behaviour asks a connection handler to do.
pub struct InEvent {
    pub(crate) protocol: StreamProtocol,
    pub(crate) timeout: std::time::Duration,
    pub(crate) reply: Reply,
}

impl std::fmt::Debug for InEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InEvent")
            .field("protocol", &self.protocol)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// What a connection handler reports back to the behaviour.
#[derive(Debug)]
pub enum OutEvent {
    Inbound {
        protocol: StreamProtocol,
        stream: Libp2pStream,
    },
}

pub struct Handler {
    shared: Arc<Mutex<Shared>>,
    /// The swarm's id for this connection, needed to attribute a negotiated
    /// stream to it: stream counts are kept per connection.
    connection_id: libp2p::swarm::ConnectionId,
    remote: PeerId,
    queue: VecDeque<InEvent>,
    /// Inbound streams negotiated on this connection, waiting to be handed to
    /// the behaviour.
    inbound: VecDeque<OutEvent>,
    /// One outbound negotiation in flight per connection: this keeps the
    /// reply/upgrade pairing unambiguous, since the handler sees one outbound
    /// result at a time.
    in_flight: Option<Reply>,
}

impl Handler {
    pub(crate) fn new(
        shared: Arc<Mutex<Shared>>,
        connection_id: libp2p::swarm::ConnectionId,
        remote: PeerId,
    ) -> Self {
        Self {
            shared,
            connection_id,
            remote,
            queue: VecDeque::new(),
            inbound: VecDeque::new(),
            in_flight: None,
        }
    }
}

impl Drop for Handler {
    /// A connection closing mid-negotiation drops the handler with the
    /// caller's reply still parked. Answer it explicitly so the caller sees
    /// `NoConnection` (the connection is gone) rather than a bare channel
    /// close. Emptying the queue first is what matters; `Reply::drop` does the
    /// answering, so nothing is sent here.
    fn drop(&mut self) {
        self.in_flight = None;
        self.queue.clear();
    }
}

impl ConnectionHandler for Handler {
    type FromBehaviour = InEvent;
    type ToBehaviour = OutEvent;
    type InboundProtocol = Upgrade;
    type OutboundProtocol = Upgrade;
    type InboundOpenInfo = ();
    type OutboundOpenInfo = ();

    fn listen_protocol(&self) -> SubstreamProtocol<Self::InboundProtocol> {
        // A handler registered after the connection was established still
        // works because the handler is looked up per inbound stream.
        // Recomputing the set here does the same, and it is also what identify
        // advertises.
        SubstreamProtocol::new(
            Upgrade {
                protocols: Shared::lock(&self.shared).protocols(),
            },
            (),
        )
    }

    fn on_behaviour_event(&mut self, event: Self::FromBehaviour) {
        self.queue.push_back(event);
    }

    fn poll(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<ConnectionHandlerEvent<Self::OutboundProtocol, (), Self::ToBehaviour>> {
        if let Some(event) = self.inbound.pop_front() {
            return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(event));
        }
        if self.in_flight.is_some() {
            return Poll::Pending;
        }
        let Some(event) = self.queue.pop_front() else {
            return Poll::Pending;
        };
        self.in_flight = Some(event.reply);
        Poll::Ready(ConnectionHandlerEvent::OutboundSubstreamRequest {
            protocol: SubstreamProtocol::new(
                Upgrade {
                    protocols: vec![event.protocol],
                },
                (),
            )
            .with_timeout(event.timeout),
        })
    }

    fn on_connection_event(
        &mut self,
        event: libp2p::swarm::handler::ConnectionEvent<
            Self::InboundProtocol,
            Self::OutboundProtocol,
        >,
    ) {
        use libp2p::swarm::handler::ConnectionEvent;
        match event {
            ConnectionEvent::FullyNegotiatedInbound(inbound) => {
                // The behaviour owns the queues and knows this connection's
                // relay-ness, so the negotiated stream is forwarded there.
                let (stream, protocol) = inbound.protocol;
                self.inbound
                    .push_back(OutEvent::Inbound { protocol, stream });
            }
            ConnectionEvent::FullyNegotiatedOutbound(FullyNegotiatedOutbound {
                protocol: (stream, _),
                ..
            }) => {
                if let Some(reply) = self.in_flight.take() {
                    // The outbound scope is opened before negotiation: a
                    // refusal here resets the negotiated stream and fails the
                    // open with `StreamResourceLimitExceeded`.
                    let scope = match Shared::lock(&self.shared).rcmgr.clone() {
                        Some(rcmgr) => {
                            match rcmgr.open_stream(self.remote, crate::rcmgr::Direction::Outbound)
                            {
                                Ok(scope) => Some(scope),
                                Err(e) => {
                                    tracing::debug!(
                                        peer = %crate::short_peer_id(&self.remote),
                                        %e,
                                        "resetting outbound stream: resource limit exceeded"
                                    );
                                    reply.send(Err(e));
                                    return;
                                }
                            }
                        }
                        None => None,
                    };
                    let (counts, command_tx) = {
                        let shared = Shared::lock(&self.shared);
                        (shared.counts.clone(), shared.command_tx.clone())
                    };
                    reply.send(Ok(Stream::new(
                        stream,
                        counts,
                        self.connection_id,
                        self.remote,
                        scope,
                        command_tx,
                    )));
                }
            }
            ConnectionEvent::DialUpgradeError(DialUpgradeError { error, .. }) => {
                if let Some(reply) = self.in_flight.take() {
                    reply.send(Err(match error {
                        libp2p::swarm::StreamUpgradeError::Timeout => Error::Timeout,
                        libp2p::swarm::StreamUpgradeError::NegotiationFailed => {
                            Error::UnsupportedProtocols
                        }
                        other => Error::Transport(crate::redact_peer_addrs(&other.to_string())),
                    }));
                }
            }
            _ => {}
        }
    }
}
