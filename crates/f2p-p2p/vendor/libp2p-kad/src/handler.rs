// Copyright 2018 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use std::{
    collections::VecDeque,
    error, fmt, io,
    marker::PhantomData,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use either::Either;
use futures::{SinkExt, prelude::*, stream::SelectAll};
use libp2p_core::{ConnectedPoint, upgrade};
use libp2p_identity::PeerId;
use libp2p_swarm::{
    ConnectionHandler, ConnectionHandlerEvent, Stream, StreamUpgradeError, SubstreamProtocol,
    SupportedProtocols,
    handler::{ConnectionEvent, FullyNegotiatedInbound, FullyNegotiatedOutbound},
};

use crate::{
    QueryId,
    behaviour::Mode,
    protocol::{
        KadInStreamSink, KadOutStreamSink, KadPeer, KadRequestMsg, KadResponseMsg, ProtocolConfig,
    },
    record::{self, Record},
};

const MAX_NUM_STREAMS: usize = 32;

/// go's `streamReuseTries` (`internal/net/message_manager.go:220-223`).
///
/// go counts a request against this limit only when it had to be retried
/// (`:254-256`, `:308-310`). Once more than this many retried requests have
/// gone through, the sender closes the stream after every message and falls
/// back to one-message-per-stream for the life of the connection.
const STREAM_REUSE_TRIES: usize = 3;

/// go's `dhtStreamIdleTimeout = 1 * time.Minute` (`dht_net.go:19`).
///
/// `handleNewMessage` arms a `time.AfterFunc` for the whole stream and resets
/// it after every decoded message (`:42-43`, `:81`); when it fires the stream
/// is `Reset`. Without it a peer that opens a substream and then goes silent
/// holds an inbound-substream slot until the connection itself dies — on a
/// phone that is a radio wakeup per idle stream, and the slot counts against
/// `MAX_NUM_STREAMS`.
const DHT_STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// One outbound request in the shape go's `peerMessageSender.SendRequest` /
/// `SendMessage` drives it (`internal/net/message_manager.go:225-313`).
struct OutboundRequest {
    msg: KadRequestMsg,
    query_id: QueryId,
    /// Whether the peer will answer this message, i.e. `SendRequest` rather
    /// than `SendMessage`. go picks the function by message type
    /// (`pb/protocol_messenger.go`): only `ADD_PROVIDER` goes out via
    /// `SendMessage` (`:202`); everything else expects a response.
    wants_answer: bool,
    /// go's `retry` flag (`:231`, `:268`): whether this request has already
    /// been retried once after an I/O error.
    retried: bool,
    /// How far the request got. A retry restarts from `Write`.
    stage: OutboundStage,
    /// go arms `dhtReadMessageTimeout` around each read (`:333-343`).
    read_deadline: Option<web_time::Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutboundStage {
    /// The message has not been handed to the sink yet.
    Write,
    /// The message is in the sink's buffer; waiting for the flush.
    Flush,
    /// Waiting for the response.
    Read,
}

/// Protocol handler that manages substreams for the Kademlia protocol
/// on a single connection with a peer.
///
/// The handler will automatically open a Kademlia substream with the remote for each request we
/// make.
///
/// It also handles requests made by the remote.
pub struct Handler {
    /// Configuration of the wire protocol.
    protocol_config: ProtocolConfig,

    /// In client mode, we don't accept inbound substreams.
    mode: Mode,

    /// Next unique ID of a connection.
    next_connec_unique_id: UniqueConnecId,

    /// go's `peerMessageSender.s` (`message_manager.go:198-218`): one outbound
    /// stream per peer, reused across messages. `None` means the next request
    /// must open a new substream.
    outbound_sink: Option<KadOutStreamSink<Stream>>,

    /// go's `peerMessageSender.singleMes` (`message_manager.go:171`), a
    /// per-sender counter that only ever grows: it is incremented after a
    /// request that had to be retried succeeds (`:254-256`, `:308-310`), and
    /// once it exceeds [`STREAM_REUSE_TRIES`] every later message closes the
    /// stream instead of reusing it.
    single_mes: usize,

    /// The request go's `peerMessageSender` would be inside of right now
    /// (`:225-313`): go serializes requests per peer behind `ms.lk`, so at
    /// most one outbound request exists at a time.
    outbound: Option<OutboundRequest>,

    /// Whether an `OutboundSubstreamRequest` is awaiting its negotiation, so
    /// repeated polls do not ask for another substream.
    outbound_negotiating: bool,

    /// A retired sink whose `poll_close` (go's `ms.s.Close()`) has not
    /// finished flushing yet.
    outbound_closing: Option<KadOutStreamSink<Stream>>,

    /// The `dhtReadMessageTimeout` timer for the request currently in
    /// `OutboundStage::Read`.
    ///
    /// It must outlive a single `poll`: a freshly created `Delay` starts its
    /// clock at creation, so rebuilding it on every poll (which is what the
    /// stock code did) means the deadline is pushed forward each time and the
    /// read never times out. That leaves a silent peer `Waiting` forever and
    /// the lookup can never terminate.
    read_timer: Option<std::pin::Pin<Box<futures_timer::Delay>>>,

    /// Events produced outside `poll` (a failed stream negotiation) and
    /// reported on the next call.
    pending_events: VecDeque<HandlerEvent>,

    /// List of outbound substreams that are waiting to become active next.
    /// Contains the request we want to send, and the user data if we expect an answer.
    pending_messages: VecDeque<(KadRequestMsg, QueryId)>,

    /// List of active inbound substreams with the state they are in.
    inbound_substreams: SelectAll<InboundSubstreamState>,

    /// The connected endpoint of the connection that the handler
    /// is associated with.
    endpoint: ConnectedPoint,

    /// The [`PeerId`] of the remote.
    remote_peer_id: PeerId,

    /// The current state of protocol confirmation.
    protocol_status: Option<ProtocolStatus>,

    remote_supported_protocols: SupportedProtocols,
}

/// The states of protocol confirmation that a connection
/// handler transitions through.
#[derive(Debug, Copy, Clone, PartialEq)]
struct ProtocolStatus {
    /// Whether the remote node supports one of our kademlia protocols.
    supported: bool,
    /// Whether we reported the state to the behaviour.
    reported: bool,
}

/// State of an active inbound substream.
enum InboundSubstreamState {
    /// Waiting for a request from the remote.
    WaitingMessage {
        /// Whether it is the first message to be awaited on this stream.
        first: bool,
        connection_id: UniqueConnecId,
        substream: KadInStreamSink<Stream>,
        /// go's `dhtStreamIdleTimeout` (`dht_net.go:19`), reset after every
        /// decoded message (`:81`).
        idle_deadline: web_time::Instant,
    },
    /// Waiting for the behaviour to send a [`HandlerIn`] event containing the response.
    WaitingBehaviour(UniqueConnecId, KadInStreamSink<Stream>, Option<Waker>),
    /// Waiting to send an answer back to the remote.
    PendingSend(UniqueConnecId, KadInStreamSink<Stream>, KadResponseMsg),
    /// Waiting to flush an answer back to the remote.
    PendingFlush(UniqueConnecId, KadInStreamSink<Stream>),
    /// The substream is being closed.
    Closing(KadInStreamSink<Stream>),
    /// The substream was cancelled in favor of a new one.
    Cancelled,

    Poisoned {
        phantom: PhantomData<QueryId>,
    },
}

impl InboundSubstreamState {
    #[allow(clippy::result_large_err)]
    fn try_answer_with(
        &mut self,
        id: RequestId,
        msg: KadResponseMsg,
    ) -> Result<(), KadResponseMsg> {
        match std::mem::replace(
            self,
            InboundSubstreamState::Poisoned {
                phantom: PhantomData,
            },
        ) {
            InboundSubstreamState::WaitingBehaviour(conn_id, substream, mut waker)
                if conn_id == id.connec_unique_id =>
            {
                *self = InboundSubstreamState::PendingSend(conn_id, substream, msg);

                if let Some(waker) = waker.take() {
                    waker.wake();
                }

                Ok(())
            }
            other => {
                *self = other;

                Err(msg)
            }
        }
    }

    fn close(&mut self) {
        match std::mem::replace(
            self,
            InboundSubstreamState::Poisoned {
                phantom: PhantomData,
            },
        ) {
            InboundSubstreamState::WaitingMessage { substream, .. }
            | InboundSubstreamState::WaitingBehaviour(_, substream, _)
            | InboundSubstreamState::PendingSend(_, substream, _)
            | InboundSubstreamState::PendingFlush(_, substream)
            | InboundSubstreamState::Closing(substream) => {
                *self = InboundSubstreamState::Closing(substream);
            }
            InboundSubstreamState::Cancelled => {
                *self = InboundSubstreamState::Cancelled;
            }
            InboundSubstreamState::Poisoned { .. } => unreachable!(),
        }
    }
}

/// Event produced by the Kademlia handler.
#[derive(Debug)]
pub enum HandlerEvent {
    /// The configured protocol name has been confirmed by the peer through
    /// a successfully negotiated substream or by learning the supported protocols of the remote.
    ProtocolConfirmed { endpoint: ConnectedPoint },
    /// The configured protocol name(s) are not or no longer supported by the peer on the provided
    /// connection and it should be removed from the routing table.
    ProtocolNotSupported { endpoint: ConnectedPoint },

    /// Request for the list of nodes whose IDs are the closest to `key`. The number of nodes
    /// returned is not specified, but should be around 20.
    FindNodeReq {
        /// The key for which to locate the closest nodes.
        key: Vec<u8>,
        /// Identifier of the request. Needs to be passed back when answering.
        request_id: RequestId,
    },

    /// Response to an `HandlerIn::FindNodeReq`.
    FindNodeRes {
        /// Results of the request.
        closer_peers: Vec<KadPeer>,
        /// The user data passed to the `FindNodeReq`.
        query_id: QueryId,
    },

    /// Same as `FindNodeReq`, but should also return the entries of the local providers list for
    /// this key.
    GetProvidersReq {
        /// The key for which providers are requested.
        key: record::Key,
        /// Identifier of the request. Needs to be passed back when answering.
        request_id: RequestId,
    },

    /// Response to an `HandlerIn::GetProvidersReq`.
    GetProvidersRes {
        /// Nodes closest to the key.
        closer_peers: Vec<KadPeer>,
        /// Known providers for this key.
        provider_peers: Vec<KadPeer>,
        /// The user data passed to the `GetProvidersReq`.
        query_id: QueryId,
    },

    /// An error happened when performing a query.
    QueryError {
        /// The error that happened.
        error: HandlerQueryErr,
        /// The user data passed to the query.
        query_id: QueryId,
    },

    /// The peer announced itself as a provider of a key.
    AddProvider {
        /// The key for which the peer is a provider of the associated value.
        key: record::Key,
        /// The peer that is the provider of the value for `key`.
        provider: KadPeer,
    },

    /// Request to get a value from the dht records
    GetRecord {
        /// Key for which we should look in the dht
        key: record::Key,
        /// Identifier of the request. Needs to be passed back when answering.
        request_id: RequestId,
    },

    /// Response to a `HandlerIn::GetRecord`.
    GetRecordRes {
        /// The result is present if the key has been found
        record: Option<Record>,
        /// Nodes closest to the key.
        closer_peers: Vec<KadPeer>,
        /// The user data passed to the `GetValue`.
        query_id: QueryId,
    },

    /// Request to put a value in the dht records
    PutRecord {
        record: Record,
        /// Identifier of the request. Needs to be passed back when answering.
        request_id: RequestId,
    },

    /// Response to a request to store a record.
    PutRecordRes {
        /// The key of the stored record.
        key: record::Key,
        /// The value of the stored record.
        value: Vec<u8>,
        /// The user data passed to the `PutValue`.
        query_id: QueryId,
    },
}

/// Error that can happen when requesting an RPC query.
#[derive(Debug)]
pub enum HandlerQueryErr {
    /// Received an answer that doesn't correspond to the request.
    UnexpectedMessage,
    /// I/O error in the substream.
    Io(io::Error),
}

impl fmt::Display for HandlerQueryErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandlerQueryErr::UnexpectedMessage => {
                write!(
                    f,
                    "Remote answered our Kademlia RPC query with the wrong message type"
                )
            }
            HandlerQueryErr::Io(err) => {
                write!(f, "I/O error during a Kademlia RPC query: {err}")
            }
        }
    }
}

impl error::Error for HandlerQueryErr {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            HandlerQueryErr::UnexpectedMessage => None,
            HandlerQueryErr::Io(err) => Some(err),
        }
    }
}

/// Event to send to the handler.
#[derive(Debug)]
pub enum HandlerIn {
    /// Resets the (sub)stream associated with the given request ID,
    /// thus signaling an error to the remote.
    ///
    /// Explicitly resetting the (sub)stream associated with a request
    /// can be used as an alternative to letting requests simply time
    /// out on the remote peer, thus potentially avoiding some delay
    /// for the query on the remote.
    Reset(RequestId),

    /// Change the connection to the specified mode.
    ReconfigureMode { new_mode: Mode },

    /// Request for the list of nodes whose IDs are the closest to `key`. The number of nodes
    /// returned is not specified, but should be around 20.
    FindNodeReq {
        /// Identifier of the node.
        key: Vec<u8>,
        /// ID of the query that generated this request.
        query_id: QueryId,
    },

    /// Response to a `FindNodeReq`.
    FindNodeRes {
        /// Results of the request.
        closer_peers: Vec<KadPeer>,
        /// Identifier of the request that was made by the remote.
        ///
        /// It is a logic error to use an id of the handler of a different node.
        request_id: RequestId,
    },

    /// Same as `FindNodeReq`, but should also return the entries of the local providers list for
    /// this key.
    GetProvidersReq {
        /// Identifier being searched.
        key: record::Key,
        /// ID of the query that generated this request.
        query_id: QueryId,
    },

    /// Response to a `GetProvidersReq`.
    GetProvidersRes {
        /// Nodes closest to the key.
        closer_peers: Vec<KadPeer>,
        /// Known providers for this key.
        provider_peers: Vec<KadPeer>,
        /// Identifier of the request that was made by the remote.
        ///
        /// It is a logic error to use an id of the handler of a different node.
        request_id: RequestId,
    },

    /// Indicates that this provider is known for this key.
    ///
    /// The API of the handler doesn't expose any event that allows you to know whether this
    /// succeeded.
    AddProvider {
        /// Key for which we should add providers.
        key: record::Key,
        /// Known provider for this key.
        provider: KadPeer,
        /// ID of the query that generated this request.
        query_id: QueryId,
    },

    /// Request to retrieve a record from the DHT.
    GetRecord {
        /// The key of the record.
        key: record::Key,
        /// ID of the query that generated this request.
        query_id: QueryId,
    },

    /// Response to a `GetRecord` request.
    GetRecordRes {
        /// The value that might have been found in our storage.
        record: Option<Record>,
        /// Nodes that are closer to the key we were searching for.
        closer_peers: Vec<KadPeer>,
        /// Identifier of the request that was made by the remote.
        request_id: RequestId,
    },

    /// Put a value into the dht records.
    PutRecord {
        record: Record,
        /// ID of the query that generated this request.
        query_id: QueryId,
    },

    /// Response to a `PutRecord`.
    PutRecordRes {
        /// Key of the value that was put.
        key: record::Key,
        /// Value that was put.
        value: Vec<u8>,
        /// Identifier of the request that was made by the remote.
        request_id: RequestId,
    },
}

/// Unique identifier for a request. Must be passed back in order to answer a request from
/// the remote.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub struct RequestId {
    /// Unique identifier for an incoming connection.
    connec_unique_id: UniqueConnecId,
}

/// Unique identifier for a connection.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct UniqueConnecId(u64);

impl Handler {
    pub fn new(
        protocol_config: ProtocolConfig,
        endpoint: ConnectedPoint,
        remote_peer_id: PeerId,
        mode: Mode,
    ) -> Self {
        match &endpoint {
            ConnectedPoint::Dialer { .. } => {
                tracing::debug!(
                    peer=%remote_peer_id,
                    mode=%mode,
                    "New outbound connection"
                );
            }
            ConnectedPoint::Listener { .. } => {
                tracing::debug!(
                    peer=%remote_peer_id,
                    mode=%mode,
                    "New inbound connection"
                );
            }
        }

        Handler {
            protocol_config,
            mode,
            endpoint,
            remote_peer_id,
            next_connec_unique_id: UniqueConnecId(0),
            inbound_substreams: Default::default(),
            pending_messages: Default::default(),
            outbound_sink: None,
            single_mes: 0,
            outbound: None,
            outbound_negotiating: false,
            outbound_closing: None,
            read_timer: None,
            pending_events: Default::default(),
            protocol_status: None,
            remote_supported_protocols: Default::default(),
        }
    }

    fn on_fully_negotiated_outbound(
        &mut self,
        FullyNegotiatedOutbound {
            protocol: stream,
            info: (),
        }: FullyNegotiatedOutbound<<Self as ConnectionHandler>::OutboundProtocol>,
    ) {
        // The negotiated stream becomes the reused outbound sink
        // (`message_manager.go:198-218`, `prep`). If a sink is already
        // installed the negotiation raced a reuse; the fresh stream is
        // dropped, which resets it, and the live one keeps serving.
        if self.outbound_sink.is_none() {
            self.outbound_sink = Some(stream);
        }
        self.outbound_negotiating = false;

        if self.protocol_status.is_none() {
            // Upon the first successfully negotiated substream, we know that the
            // remote is configured with the same protocol name and we want
            // the behaviour to add this peer to the routing table, if possible.
            self.protocol_status = Some(ProtocolStatus {
                supported: true,
                reported: false,
            });
        }
    }

    fn on_fully_negotiated_inbound(
        &mut self,
        FullyNegotiatedInbound { protocol, .. }: FullyNegotiatedInbound<
            <Self as ConnectionHandler>::InboundProtocol,
        >,
    ) {
        // If `self.allow_listening` is false, then we produced a `DeniedUpgrade` and `protocol`
        // is a `Infallible`.
        let protocol = match protocol {
            future::Either::Left(p) => p,
            future::Either::Right(p) => libp2p_core::util::unreachable(p),
        };

        if self.protocol_status.is_none() {
            // Upon the first successfully negotiated substream, we know that the
            // remote is configured with the same protocol name and we want
            // the behaviour to add this peer to the routing table, if possible.
            self.protocol_status = Some(ProtocolStatus {
                supported: true,
                reported: false,
            });
        }

        if self.inbound_substreams.len() == MAX_NUM_STREAMS {
            if let Some(s) = self.inbound_substreams.iter_mut().find(|s| {
                matches!(
                    s,
                    // An inbound substream waiting to be reused.
                    InboundSubstreamState::WaitingMessage { first: false, .. }
                )
            }) {
                *s = InboundSubstreamState::Cancelled;
                tracing::debug!(
                    peer=?self.remote_peer_id,
                    "New inbound substream to peer exceeds inbound substream limit. \
                    Removed older substream waiting to be reused."
                )
            } else {
                tracing::warn!(
                    peer=?self.remote_peer_id,
                    "New inbound substream to peer exceeds inbound substream limit. \
                     No older substream waiting to be reused. Dropping new substream."
                );
                return;
            }
        }

        let connec_unique_id = self.next_connec_unique_id;
        self.next_connec_unique_id.0 += 1;
        self.inbound_substreams
            .push(InboundSubstreamState::WaitingMessage {
                first: true,
                connection_id: connec_unique_id,
                substream: protocol,
                idle_deadline: web_time::Instant::now() + DHT_STREAM_IDLE_TIMEOUT,
            });
    }

    /// Drives one outbound request at a time, as go's per-peer
    /// `peerMessageSender` does behind `ms.lk` (`internal/net/message_manager.go:225-313`).
    ///
    /// go's `SendRequest` does not close the stream after one message: it
    /// keeps `ms.s` and reuses it (`:198-218`). An I/O error — a failed write,
    /// a read failure, or `dhtReadMessageTimeout` (`:333-343`) — resets the
    /// stream and retries the request once (`:237-247`, `:274-302`); the retry
    /// opens a fresh stream through `prep`. The second failure is reported as
    /// `QueryError`.
    ///
    /// `singleMes` (`:171`) counts only requests that had to be retried
    /// (`:254-256`, `:308-310`). Once it exceeds [`STREAM_REUSE_TRIES`], go
    /// stops reusing and closes the stream after every message, reverting to
    /// one-message-per-stream (`:251-256`, `:304-312`).
    fn poll_outbound(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ConnectionHandlerEvent<ProtocolConfig, (), HandlerEvent>> {
        enum Step {
            /// The request advanced; loop to the next stage.
            Continue,
            Pending,
            /// The request completed; `Some` carries the response to report.
            Complete(Option<KadResponseMsg>),
            /// go's write or read error path, retried once at most.
            IoFailed(io::Error),
        }

        loop {
            // Finish a retired stream's FIN before opening the next one, as
            // go's `ms.s.Close()` completes synchronously (`:252`, `:306`).
            if self.poll_close_retired(cx).is_pending() {
                return Poll::Pending;
            }

            if self.outbound.is_none() {
                let Some((msg, query_id)) = self.pending_messages.pop_front() else {
                    return Poll::Pending;
                };
                self.outbound = Some(OutboundRequest {
                    wants_answer: !matches!(msg, KadRequestMsg::AddProvider { .. }),
                    msg,
                    query_id,
                    retried: false,
                    stage: OutboundStage::Write,
                    read_deadline: None,
                });
            }

            if self.outbound_sink.is_none() {
                // go's `prep` (`:198-218`): open a stream when there is none.
                if self.outbound_negotiating {
                    return Poll::Pending;
                }
                self.outbound_negotiating = true;
                return Poll::Ready(ConnectionHandlerEvent::OutboundSubstreamRequest {
                    protocol: SubstreamProtocol::new(self.protocol_config.clone(), ()),
                });
            }

            let read_timeout = self.protocol_config.substreams_timeout_s();
            let step = {
                let req = self.outbound.as_mut().expect("a request is in flight");
                let sink = self.outbound_sink.as_mut().expect("checked above");

                match req.stage {
                    OutboundStage::Write => match Pin::new(&mut *sink).start_send(req.msg.clone())
                    {
                        Ok(()) => {
                            req.stage = OutboundStage::Flush;
                            Step::Continue
                        }
                        Err(e) => Step::IoFailed(e),
                    },
                    OutboundStage::Flush => match sink.poll_flush_unpin(cx) {
                        Poll::Ready(Ok(())) => {
                            if req.wants_answer {
                                req.stage = OutboundStage::Read;
                                req.read_deadline =
                                    Some(web_time::Instant::now() + read_timeout);
                                // Fresh request, fresh deadline: drop any timer
                                // left over from the previous response.
                                self.read_timer = None;
                                Step::Continue
                            } else {
                                Step::Complete(None)
                            }
                        }
                        // `writeMsg` includes the flush (`:316-318`), so a
                        // flush failure is a write failure.
                        Poll::Ready(Err(e)) => Step::IoFailed(e),
                        Poll::Pending => Step::Pending,
                    },
                    OutboundStage::Read => match sink.poll_next_unpin(cx) {
                        Poll::Ready(Some(Ok(msg))) => Step::Complete(Some(msg)),
                        Poll::Ready(Some(Err(e))) => Step::IoFailed(e),
                        Poll::Ready(None) => Step::IoFailed(io::ErrorKind::UnexpectedEof.into()),
                        Poll::Pending => {
                            // go races every read against
                            // `dhtReadMessageTimeout` (`:320-344`), and a
                            // timeout is retried like any other read error.
                            // The vendored timeout defaults to the same 10 s.
                            //
                            // The timer is created once, when the request
                            // entered `Read`, and kept in `read_timer`; a
                            // per-poll rebuild would restart the clock and the
                            // deadline would never fire.
                            let deadline = req.read_deadline.expect("set when entering Read");
                            let timer = self.read_timer.get_or_insert_with(|| {
                                Box::pin(futures_timer::Delay::new(
                                    deadline.saturating_duration_since(web_time::Instant::now()),
                                ))
                            });
                            match timer.as_mut().poll(cx) {
                                Poll::Ready(()) => Step::IoFailed(io::ErrorKind::TimedOut.into()),
                                Poll::Pending => Step::Pending,
                            }
                        }
                    },
                }
            };

            match step {
                Step::Continue => continue,
                Step::Pending => return Poll::Pending,
                Step::Complete(response) => {
                    let req = self.outbound.take().expect("a request is in flight");
                    if self.single_mes > STREAM_REUSE_TRIES {
                        // go closes the stream after the message that found
                        // `singleMes` already past the limit (`:251-256`,
                        // `:304-312`).
                        self.retire_sink(cx);
                    } else if req.retried {
                        self.single_mes += 1;
                    }
                    if let Some(response) = response {
                        return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(
                            process_kad_response(response, req.query_id),
                        ));
                    }
                    continue;
                }
                Step::IoFailed(err) => {
                    self.read_timer = None;
                    // go resets the stream on any write or read error
                    // (`:238`, `:275`, `:289`). Dropping the sink is a
                    // yamux RST, the same wire effect as `ms.s.Reset()`.
                    self.outbound_sink = None;
                    self.outbound_negotiating = false;
                    let req = self.outbound.as_mut().expect("a request is in flight");
                    // go also skips the retry when the read failed because
                    // the caller's context was cancelled (`:291-294`).
                    // rust-libp2p never hands the handler that cancellation,
                    // so the retry always happens; `dhtReadMessageTimeout`
                    // keeps it bounded.
                    if req.retried {
                        let req = self.outbound.take().expect("a request is in flight");
                        return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(
                            HandlerEvent::QueryError {
                                error: HandlerQueryErr::Io(err),
                                query_id: req.query_id,
                            },
                        ));
                    }
                    req.retried = true;
                    req.stage = OutboundStage::Write;
                    req.read_deadline = None;
                }
            }
        }
    }

    /// go's `ms.s.Close()` (`message_manager.go:252`, `:306`): a clean FIN,
    /// not the RST a dropped stream would send.
    fn retire_sink(&mut self, cx: &mut Context<'_>) {
        let Some(mut sink) = self.outbound_sink.take() else {
            return;
        };
        match Pin::new(&mut sink).poll_close(cx) {
            // go discards the error from `ms.s.Close()`.
            Poll::Ready(_) => {}
            Poll::Pending => self.outbound_closing = Some(sink),
        }
    }

    /// Drives a retired sink's FIN to completion.
    fn poll_close_retired(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let Some(mut sink) = self.outbound_closing.take() else {
            return Poll::Ready(());
        };
        match Pin::new(&mut sink).poll_close(cx) {
            Poll::Ready(_) => Poll::Ready(()),
            Poll::Pending => {
                self.outbound_closing = Some(sink);
                Poll::Pending
            }
        }
    }
}

impl ConnectionHandler for Handler {
    type FromBehaviour = HandlerIn;
    type ToBehaviour = HandlerEvent;
    type InboundProtocol = Either<ProtocolConfig, upgrade::DeniedUpgrade>;
    type OutboundProtocol = ProtocolConfig;
    type OutboundOpenInfo = ();
    type InboundOpenInfo = ();

    fn listen_protocol(&self) -> SubstreamProtocol<Self::InboundProtocol> {
        match self.mode {
            Mode::Server => SubstreamProtocol::new(Either::Left(self.protocol_config.clone()), ()),
            Mode::Client => SubstreamProtocol::new(Either::Right(upgrade::DeniedUpgrade), ()),
        }
    }

    fn on_behaviour_event(&mut self, message: HandlerIn) {
        match message {
            HandlerIn::Reset(request_id) => {
                if let Some(state) = self
                    .inbound_substreams
                    .iter_mut()
                    .find(|state| match state {
                        InboundSubstreamState::WaitingBehaviour(conn_id, _, _) => {
                            conn_id == &request_id.connec_unique_id
                        }
                        _ => false,
                    })
                {
                    state.close();
                }
            }
            HandlerIn::FindNodeReq { key, query_id } => {
                let msg = KadRequestMsg::FindNode { key };
                self.pending_messages.push_back((msg, query_id));
            }
            HandlerIn::FindNodeRes {
                closer_peers,
                request_id,
            } => self.answer_pending_request(request_id, KadResponseMsg::FindNode { closer_peers }),
            HandlerIn::GetProvidersReq { key, query_id } => {
                let msg = KadRequestMsg::GetProviders { key };
                self.pending_messages.push_back((msg, query_id));
            }
            HandlerIn::GetProvidersRes {
                closer_peers,
                provider_peers,
                request_id,
            } => self.answer_pending_request(
                request_id,
                KadResponseMsg::GetProviders {
                    closer_peers,
                    provider_peers,
                },
            ),
            HandlerIn::AddProvider {
                key,
                provider,
                query_id,
            } => {
                let msg = KadRequestMsg::AddProvider { key, provider };
                self.pending_messages.push_back((msg, query_id));
            }
            HandlerIn::GetRecord { key, query_id } => {
                let msg = KadRequestMsg::GetValue { key };
                self.pending_messages.push_back((msg, query_id));
            }
            HandlerIn::PutRecord { record, query_id } => {
                let msg = KadRequestMsg::PutValue { record };
                self.pending_messages.push_back((msg, query_id));
            }
            HandlerIn::GetRecordRes {
                record,
                closer_peers,
                request_id,
            } => {
                self.answer_pending_request(
                    request_id,
                    KadResponseMsg::GetValue {
                        record,
                        closer_peers,
                    },
                );
            }
            HandlerIn::PutRecordRes {
                key,
                request_id,
                value,
            } => {
                self.answer_pending_request(request_id, KadResponseMsg::PutValue { key, value });
            }
            HandlerIn::ReconfigureMode { new_mode } => {
                let peer = self.remote_peer_id;

                match &self.endpoint {
                    ConnectedPoint::Dialer { .. } => {
                        tracing::debug!(
                            %peer,
                            mode=%new_mode,
                            "Changed mode on outbound connection"
                        )
                    }
                    ConnectedPoint::Listener { local_addr, .. } => {
                        tracing::debug!(
                            %peer,
                            mode=%new_mode,
                            local_address=%local_addr,
                            "Changed mode on inbound connection assuming that one of our external addresses routes to the local address")
                    }
                }

                self.mode = new_mode;
                // go's `moveToClientMode` (`dht.go:801-821`) does more than stop
                // accepting new substreams: it walks every connection and
                // `Reset()`s every inbound stream still using a DHT protocol.
                // Switching to `DeniedUpgrade` only affects future streams, so
                // without this an open DHT stream from before the mode switch
                // would keep being answered in client mode. go resets rather
                // than closes gracefully (`dht_net.go:31`, `dht.go:816`).
                if new_mode == Mode::Client {
                    for state in self.inbound_substreams.iter_mut() {
                        state.close();
                    }
                }
            }
        }
    }

    #[tracing::instrument(level = "trace", name = "ConnectionHandler::poll", skip(self, cx))]
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ConnectionHandlerEvent<Self::OutboundProtocol, (), Self::ToBehaviour>> {
        if let Some(event) = self.pending_events.pop_front() {
            return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(event));
        }
        match &mut self.protocol_status {
            Some(status) if !status.reported => {
                status.reported = true;
                let event = if status.supported {
                    HandlerEvent::ProtocolConfirmed {
                        endpoint: self.endpoint.clone(),
                    }
                } else {
                    HandlerEvent::ProtocolNotSupported {
                        endpoint: self.endpoint.clone(),
                    }
                };

                return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(event));
            }
            _ => {}
        }

        if let Poll::Ready(Some(event)) = self.inbound_substreams.poll_next_unpin(cx) {
            return Poll::Ready(event);
        }

        self.poll_outbound(cx)
    }

    fn on_connection_event(
        &mut self,
        event: ConnectionEvent<Self::InboundProtocol, Self::OutboundProtocol>,
    ) {
        match event {
            ConnectionEvent::FullyNegotiatedOutbound(fully_negotiated_outbound) => {
                self.on_fully_negotiated_outbound(fully_negotiated_outbound)
            }
            ConnectionEvent::FullyNegotiatedInbound(fully_negotiated_inbound) => {
                self.on_fully_negotiated_inbound(fully_negotiated_inbound)
            }
            ConnectionEvent::DialUpgradeError(ev) => {
                // go's `prep` failure (`message_manager.go:209-212`): the
                // request that asked for this stream fails with the upgrade
                // error. Events cannot be returned from this callback, so the
                // failure is queued for `poll`.
                self.outbound_negotiating = false;
                if self.outbound_sink.is_none()
                    && let Some(req) = self.outbound.take()
                {
                    let error = match ev.error {
                        StreamUpgradeError::Timeout => io::ErrorKind::TimedOut.into(),
                        StreamUpgradeError::NegotiationFailed => io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            "protocol not supported",
                        ),
                        StreamUpgradeError::Apply(e) => e,
                        StreamUpgradeError::Io(e) => e,
                    };
                    self.pending_events
                        .push_back(HandlerEvent::QueryError {
                            error: HandlerQueryErr::Io(error),
                            query_id: req.query_id,
                        });
                }
            }
            ConnectionEvent::RemoteProtocolsChange(change) => {
                let dirty = self.remote_supported_protocols.on_protocols_change(change);

                if dirty {
                    let remote_supports_our_kademlia_protocols = self
                        .remote_supported_protocols
                        .iter()
                        .any(|p| self.protocol_config.protocol_names().contains(p));

                    self.protocol_status = Some(compute_new_protocol_status(
                        remote_supports_our_kademlia_protocols,
                        self.protocol_status,
                    ))
                }
            }
            _ => {}
        }
    }
}

fn compute_new_protocol_status(
    now_supported: bool,
    current_status: Option<ProtocolStatus>,
) -> ProtocolStatus {
    let Some(current_status) = current_status else {
        return ProtocolStatus {
            supported: now_supported,
            reported: false,
        };
    };

    if now_supported == current_status.supported {
        return ProtocolStatus {
            supported: now_supported,
            reported: true,
        };
    }

    if now_supported {
        tracing::debug!("Remote now supports our kademlia protocol");
    } else {
        tracing::debug!("Remote no longer supports our kademlia protocol");
    }

    ProtocolStatus {
        supported: now_supported,
        reported: false,
    }
}

impl Handler {
    fn answer_pending_request(&mut self, request_id: RequestId, mut msg: KadResponseMsg) {
        for state in self.inbound_substreams.iter_mut() {
            match state.try_answer_with(request_id, msg) {
                Ok(()) => return,
                Err(m) => {
                    msg = m;
                }
            }
        }

        debug_assert!(false, "Cannot find inbound substream for {request_id:?}")
    }
}

impl futures::Stream for InboundSubstreamState {
    type Item = ConnectionHandlerEvent<ProtocolConfig, (), HandlerEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            match std::mem::replace(
                this,
                Self::Poisoned {
                    phantom: PhantomData,
                },
            ) {
                InboundSubstreamState::WaitingMessage {
                    first,
                    connection_id,
                    mut substream,
                    idle_deadline,
                } => {
                    // go's `time.AfterFunc(dhtStreamIdleTimeout, ...)` resets
                    // the stream when nothing arrives (`dht_net.go:42-43`).
                    if web_time::Instant::now() >= idle_deadline {
                        tracing::debug!("inbound DHT stream idle past dhtStreamIdleTimeout, resetting");
                        return Poll::Ready(None);
                    }
                    // The deadline has no future to wake us: the substream's
                    // own poll may never be ready. Arm a timer so a silent peer
                    // is noticed even when no message ever arrives.
                    let timer = futures_timer::Delay::new(idle_deadline - web_time::Instant::now());
                    futures::pin_mut!(timer);
                    let polled = match substream.poll_next_unpin(cx) {
                        Poll::Ready(r) => Poll::Ready(r),
                        Poll::Pending => match timer.poll_unpin(cx) {
                            Poll::Ready(()) => {
                                tracing::debug!(
                                    "inbound DHT stream idle past dhtStreamIdleTimeout, resetting"
                                );
                                Poll::Ready(None)
                            }
                            Poll::Pending => Poll::Pending,
                        },
                    };
                    match polled {
                    Poll::Ready(Some(Ok(KadRequestMsg::Ping))) => {
                        // go answers every PING with its own message echoed
                        // back (`handlePing`, `handlers.go:128-132`), and
                        // `pingAndEvictPeers` (`rtrefresh/rt_refresh_manager.go:165-170`)
                        // removes a routing-table peer that does not answer.
                        // Closing the stream here — what the stock handler did
                        // — makes this node look dead to every go peer's
                        // liveness sweep, so it gets evicted from their tables
                        // within one refresh cycle.
                        *this = InboundSubstreamState::PendingSend(
                            connection_id,
                            substream,
                            KadResponseMsg::Pong,
                        );
                    }
                    Poll::Ready(Some(Ok(KadRequestMsg::FindNode { key }))) => {
                        *this =
                            InboundSubstreamState::WaitingBehaviour(connection_id, substream, None);
                        return Poll::Ready(Some(ConnectionHandlerEvent::NotifyBehaviour(
                            HandlerEvent::FindNodeReq {
                                key,
                                request_id: RequestId {
                                    connec_unique_id: connection_id,
                                },
                            },
                        )));
                    }
                    Poll::Ready(Some(Ok(KadRequestMsg::GetProviders { key }))) => {
                        *this =
                            InboundSubstreamState::WaitingBehaviour(connection_id, substream, None);
                        return Poll::Ready(Some(ConnectionHandlerEvent::NotifyBehaviour(
                            HandlerEvent::GetProvidersReq {
                                key,
                                request_id: RequestId {
                                    connec_unique_id: connection_id,
                                },
                            },
                        )));
                    }
                    Poll::Ready(Some(Ok(KadRequestMsg::AddProvider { key, provider }))) => {
                        *this = InboundSubstreamState::WaitingMessage {
                            first: false,
                            connection_id,
                            substream,
                            // go resets the idle timer after every decoded
                            // message (`dht_net.go:81`).
                            idle_deadline: web_time::Instant::now() + DHT_STREAM_IDLE_TIMEOUT,
                        };
                        return Poll::Ready(Some(ConnectionHandlerEvent::NotifyBehaviour(
                            HandlerEvent::AddProvider { key, provider },
                        )));
                    }
                    Poll::Ready(Some(Ok(KadRequestMsg::GetValue { key }))) => {
                        *this =
                            InboundSubstreamState::WaitingBehaviour(connection_id, substream, None);
                        return Poll::Ready(Some(ConnectionHandlerEvent::NotifyBehaviour(
                            HandlerEvent::GetRecord {
                                key,
                                request_id: RequestId {
                                    connec_unique_id: connection_id,
                                },
                            },
                        )));
                    }
                    Poll::Ready(Some(Ok(KadRequestMsg::PutValue { record }))) => {
                        *this =
                            InboundSubstreamState::WaitingBehaviour(connection_id, substream, None);
                        return Poll::Ready(Some(ConnectionHandlerEvent::NotifyBehaviour(
                            HandlerEvent::PutRecord {
                                record,
                                request_id: RequestId {
                                    connec_unique_id: connection_id,
                                },
                            },
                        )));
                    }
                    Poll::Pending => {
                        *this = InboundSubstreamState::WaitingMessage {
                            first,
                            connection_id,
                            substream,
                            idle_deadline,
                        };
                        return Poll::Pending;
                    }
                    Poll::Ready(None) => {
                        return Poll::Ready(None);
                    }
                    Poll::Ready(Some(Err(e))) => {
                        tracing::trace!("Inbound substream error: {:?}", e);
                        return Poll::Ready(None);
                    }
                    }
                }
                InboundSubstreamState::WaitingBehaviour(id, substream, _) => {
                    *this = InboundSubstreamState::WaitingBehaviour(
                        id,
                        substream,
                        Some(cx.waker().clone()),
                    );

                    return Poll::Pending;
                }
                InboundSubstreamState::PendingSend(id, mut substream, msg) => {
                    match substream.poll_ready_unpin(cx) {
                        Poll::Ready(Ok(())) => match substream.start_send_unpin(msg) {
                            Ok(()) => {
                                *this = InboundSubstreamState::PendingFlush(id, substream);
                            }
                            Err(_) => return Poll::Ready(None),
                        },
                        Poll::Pending => {
                            *this = InboundSubstreamState::PendingSend(id, substream, msg);
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(_)) => return Poll::Ready(None),
                    }
                }
                InboundSubstreamState::PendingFlush(id, mut substream) => {
                    match substream.poll_flush_unpin(cx) {
                        Poll::Ready(Ok(())) => {
                            *this = InboundSubstreamState::WaitingMessage {
                                first: false,
                                connection_id: id,
                                substream,
                                // go resets the idle timer after every decoded
                                // message (`dht_net.go:81`).
                                idle_deadline: web_time::Instant::now() + DHT_STREAM_IDLE_TIMEOUT,
                            };
                        }
                        Poll::Pending => {
                            *this = InboundSubstreamState::PendingFlush(id, substream);
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(_)) => return Poll::Ready(None),
                    }
                }
                InboundSubstreamState::Closing(mut stream) => match stream.poll_close_unpin(cx) {
                    Poll::Ready(Ok(())) | Poll::Ready(Err(_)) => return Poll::Ready(None),
                    Poll::Pending => {
                        *this = InboundSubstreamState::Closing(stream);
                        return Poll::Pending;
                    }
                },
                InboundSubstreamState::Poisoned { .. } => unreachable!(),
                InboundSubstreamState::Cancelled => return Poll::Ready(None),
            }
        }
    }
}

/// Process a Kademlia message that's supposed to be a response to one of our requests.
fn process_kad_response(event: KadResponseMsg, query_id: QueryId) -> HandlerEvent {
    // TODO: must check that the response corresponds to the request
    match event {
        KadResponseMsg::Pong => {
            // We never send out pings.
            HandlerEvent::QueryError {
                error: HandlerQueryErr::UnexpectedMessage,
                query_id,
            }
        }
        KadResponseMsg::FindNode { closer_peers } => HandlerEvent::FindNodeRes {
            closer_peers,
            query_id,
        },
        KadResponseMsg::GetProviders {
            closer_peers,
            provider_peers,
        } => HandlerEvent::GetProvidersRes {
            closer_peers,
            provider_peers,
            query_id,
        },
        KadResponseMsg::GetValue {
            record,
            closer_peers,
        } => HandlerEvent::GetRecordRes {
            record,
            closer_peers,
            query_id,
        },
        KadResponseMsg::PutValue { key, value, .. } => HandlerEvent::PutRecordRes {
            key,
            value,
            query_id,
        },
    }
}

#[cfg(test)]
mod tests {
    use quickcheck::{Arbitrary, Gen};
    use tracing_subscriber::EnvFilter;

    use super::*;

    impl Arbitrary for ProtocolStatus {
        fn arbitrary(g: &mut Gen) -> Self {
            Self {
                supported: bool::arbitrary(g),
                reported: bool::arbitrary(g),
            }
        }
    }

    #[test]
    fn compute_next_protocol_status_test() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env())
            .try_init();

        fn prop(now_supported: bool, current: Option<ProtocolStatus>) {
            let new = compute_new_protocol_status(now_supported, current);

            match current {
                None => {
                    assert!(!new.reported);
                    assert_eq!(new.supported, now_supported);
                }
                Some(current) => {
                    if current.supported == now_supported {
                        assert!(new.reported);
                    } else {
                        assert!(!new.reported);
                    }

                    assert_eq!(new.supported, now_supported);
                }
            }
        }

        quickcheck::quickcheck(prop as fn(_, _))
    }
}
