//! NAT service (AutoNAT server), wired into the node.
//!
//! The service is built out of two pieces:
//!
//! * the `/libp2p/autonat/1.0.0` handler on the **main** host, which answers
//!   dial-requests; and
//! * a **separate** swarm with a throwaway ed25519 identity and an in-memory
//!   peerstore, which performs the dial-back.
//!
//! The separation is not cosmetic. The dial-back clears the peer's addresses
//! from the peerstore and closes the connection after a success; on the main
//! host that would tear down connections the node actually needs. The dialer
//! task owns the second swarm; the server task runs the handler loop.
//!
//! The handler semantics live in the vendored
//! [`libp2p_autonat::v1::service`] module.

use std::{collections::HashMap, time::Duration};

use libp2p::{
    Multiaddr, PeerId, Swarm,
    identity::Keypair,
    swarm::{
        ConnectionId, SwarmEvent,
        dial_opts::{DialOpts, PeerCondition},
        dummy,
    },
};
use tokio::sync::mpsc;

use crate::{error::Result, node::strip_p2p};

/// A dial-back request.
///
/// Requests arrive over a channel and are answered on the oneshot, because
/// rust's `Swarm` must be polled by the task that owns it.
pub(crate) struct DialRequest {
    pub peer: PeerId,
    pub addrs: Vec<Multiaddr>,
    pub timeout: Duration,
    pub reply: tokio::sync::oneshot::Sender<Option<Multiaddr>>,
}

/// The dialer half: a throwaway swarm with its own identity.
///
/// The same transports, muxers and security transports as the main host are
/// installed; identify, the connection manager and listeners are not. This
/// swarm matches on the parts that shape the service: its own identity, its own
/// (empty) peerstore, and dialing exactly the addresses it is given.
///
/// Two pieces have no counterpart here: a connection gater and a resource
/// manager (the node configures neither anywhere), and a no-delay dial ranker
/// — the default swarm dialer is
/// already "dial the addresses now", with no ranking delay to disable.
pub(crate) fn build_dialer() -> Result<Swarm<dummy::Behaviour>> {
    let key = Keypair::generate_ed25519();
    let swarm = libp2p::SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(
            libp2p::tcp::Config::default(),
            (libp2p::tls::Config::new, libp2p::noise::Config::new),
            libp2p::yamux::Config::default,
        )
        .map_err(|e| crate::Error::Transport(crate::redact_peer_addrs(&e.to_string())))?
        .with_quic()
        .with_dns()
        .map_err(|e| crate::Error::Transport(crate::redact_peer_addrs(&e.to_string())))?
        // `dummy::Behaviour` implements `NetworkBehaviour`, so `with_behaviour`
        // returns `Result<_, Infallible>`.
        .with_behaviour(|_| dummy::Behaviour)
        .expect("infallible: dummy::Behaviour is a NetworkBehaviour")
        .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(60 * 30)))
        .build();
    Ok(swarm)
}

/// Serve [`DialRequest`]s from a dedicated swarm. One task per service.
///
/// Concurrent requests for the **same peer** are coalesced into one dial, with
/// one active attempt per peer that every caller waits on. The AutoNAT throttle
/// allows three in-flight requests per peer, so a peer that fires three quickly
/// gets one connection instead of three — and each of them would otherwise be
/// closed independently.
pub(crate) fn spawn_dialer(
    mut swarm: Swarm<dummy::Behaviour>,
    mut rx: mpsc::Receiver<DialRequest>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        // One attempt per peer with a reference count, here the callers'
        // replies in a vector.
        struct Attempt {
            peer: PeerId,
            /// One entry per caller. **Each** caller has its own deadline: a
            /// caller whose deadline expires gets its own failure while the
            /// shared dial keeps running for the rest, and the dial is only
            /// cancelled once the reference count hits zero.
            waiters: Vec<Waiter>,
        }
        struct Waiter {
            deadline: tokio::time::Instant,
            reply: tokio::sync::oneshot::Sender<Option<Multiaddr>>,
        }
        let now_plus = |d: Duration| tokio::time::Instant::now() + d;
        let mut attempts: HashMap<ConnectionId, Attempt> = HashMap::new();
        // The live dial for each peer, so a second request joins it.
        let mut per_peer: HashMap<PeerId, ConnectionId> = HashMap::new();
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                Some(req) = rx.recv() => {
                    // Joining an existing dial is the normal case for the
                    // second and third request of the same peer.
                    if let Some(conn_id) = per_peer.get(&req.peer).copied()
                        && let Some(attempt) = attempts.get_mut(&conn_id)
                    {
                        // The second caller joins the shared dial instead of
                        // starting a new one.
                        attempt.waiters.push(Waiter {
                            deadline: now_plus(req.timeout),
                            reply: req.reply,
                        });
                        continue;
                    }
                    // The request carries exactly the addresses to dial;
                    // rust's `DialOpts::addresses` always dials exactly the
                    // given set, so an empty peerstore gives the same result.
                    let opts = DialOpts::peer_id(req.peer)
                        // The dial worker is per peer and always tries,
                        // deliberately: a cancelled first caller must not
                        // cancel the shared dial.
                        .condition(PeerCondition::Always)
                        .addresses(req.addrs.clone())
                        .build();
                    let conn_id = opts.connection_id();
                    match swarm.dial(opts) {
                        Ok(()) => {
                            attempts.insert(conn_id, Attempt {
                                peer: req.peer,
                                waiters: vec![Waiter {
                                    deadline: now_plus(req.timeout),
                                    reply: req.reply,
                                }],
                            });
                            per_peer.insert(req.peer, conn_id);
                        }
                        Err(_) => {
                            let _ = req.reply.send(None);
                        }
                    }
                }
                event = futures::StreamExt::select_next_some(&mut swarm) => {
                    match event {
                        SwarmEvent::ConnectionEstablished { connection_id, endpoint, .. } => {
                            // The reported address is the dialed one, and the
                            // connection is torn down immediately so a
                            // successful dial-back leaves no session behind.
                            //
                            // A coalesced dial that has not reported yet is
                            // also `ConnectionEstablished` here, but its entry
                            // is keyed by its own connection id; only the
                            // attempt that started this dial has one.
                            if let Some(attempt) = attempts.remove(&connection_id) {
                                per_peer.remove(&attempt.peer);
                                let addr = strip_p2p(endpoint.get_remote_address());
                                swarm.close_connection(connection_id);
                                for w in attempt.waiters {
                                    let _ = w.reply.send(Some(addr.clone()));
                                }
                            }
                        }
                        SwarmEvent::OutgoingConnectionError { connection_id, .. } => {
                            if let Some(attempt) = attempts.remove(&connection_id) {
                                per_peer.remove(&attempt.peer);
                                for w in attempt.waiters {
                                    let _ = w.reply.send(None);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ = ticker.tick() => {
                    let now = tokio::time::Instant::now();
                    // Expire individual callers, not the whole attempt: a
                    // caller whose deadline ended gets its own failure while
                    // the dial worker keeps serving the others.
                    let mut abandoned: Vec<(ConnectionId, PeerId)> = Vec::new();
                    for (id, attempt) in attempts.iter_mut() {
                        let before = attempt.waiters.len();
                        let peer = attempt.peer;
                        let mut kept = Vec::with_capacity(before);
                        for w in attempt.waiters.drain(..) {
                            if now >= w.deadline {
                                let _ = w.reply.send(None);
                            } else {
                                kept.push(w);
                            }
                        }
                        attempt.waiters = kept;
                        if attempt.waiters.is_empty() && before > 0 {
                            abandoned.push((*id, peer));
                        }
                    }
                    // The reference count reached zero: cancel the shared dial
                    // and forget it.
                    for (id, peer) in abandoned {
                        attempts.remove(&id);
                        per_peer.remove(&peer);
                        let _ = swarm.disconnect_peer_id(peer);
                    }
                }
            }
        }
        for (_, attempt) in attempts.drain() {
            for w in attempt.waiters {
                let _ = w.reply.send(None);
            }
        }
    });
}

/// Serve `/libp2p/autonat/1.0.0` from the main host.
///
/// `initial` is the registration the builder made before this task started, so
/// the protocol is advertised from the first connection.
///
/// `enabled` mirrors `Enable()` / `Disable()`: disabling removes the stream
/// handler, which here means dropping [`crate::InboundStreams`] — the
/// registration disappears and new dial-requests are refused at negotiation.
/// The throttle state lives in `service`; the counters survive the toggle but
/// their reset loop does not — disabling stops it and enabling arms a fresh
/// period, so the counters freeze while disabled.
pub(crate) fn spawn_server(
    node: crate::Node,
    service: std::sync::Arc<libp2p::autonat::Service<SwarmDialer>>,
    initial: crate::InboundStreams,
    mut enabled: mpsc::Receiver<bool>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let protocol = libp2p::autonat::DEFAULT_PROTOCOL_NAME.as_ref().to_string();
        let mut inbound = initial;
        loop {
            // Enabled: answer dial-requests.
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return;
                        }
                    }
                    msg = enabled.recv() => match msg {
                        // The control channel closing means the actor is gone.
                        None => return,
                        Some(true) => {}
                        Some(false) => break,
                    },
                    s = inbound.next() => {
                        let Some(s) = s else { return };
                        // The local addresses are read at request time, not
                        // captured when the service was built.
                        let local_addrs = node.host_addrs().await.unwrap_or_default();
                        let service = service.clone();
                        tokio::spawn(async move {
                            libp2p::autonat::v1::service::handle_stream(
                                &service,
                                s.peer,
                                &s.observed_addr,
                                &local_addrs,
                                s.stream,
                            )
                            .await;
                        });
                    }
                }
            }
            // Disabled: the stream handler is removed, and the reset loop
            // stops with it.
            drop(inbound);
            service.disable();
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return;
                        }
                    }
                    msg = enabled.recv() => match msg {
                        None => return,
                        Some(false) => {}
                        Some(true) => break,
                    },
                }
            }
            // On non-wasm targets `web_time::Instant` is `std::time::Instant`
            // re-exported, which is what the vendored service uses.
            service.enable(std::time::Instant::now());
            match node.set_stream_handler(&protocol).await {
                Ok(streams) => inbound = streams,
                Err(_) => return,
            }
        }
    });
}

/// The `Dialer` implementation the vendored service calls into.
pub(crate) struct SwarmDialer {
    tx: mpsc::Sender<DialRequest>,
}

impl SwarmDialer {
    pub(crate) fn new(tx: mpsc::Sender<DialRequest>) -> Self {
        Self { tx }
    }
}

impl libp2p::autonat::Dialer for SwarmDialer {
    async fn dial_back(
        &self,
        peer: PeerId,
        addrs: Vec<Multiaddr>,
        timeout: Duration,
    ) -> Option<Multiaddr> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let req = DialRequest {
            peer,
            addrs,
            timeout,
            reply: reply_tx,
        };
        if self.tx.send(req).await.is_err() {
            return None;
        }
        // The dialer actor answers when the attempt settles; its own deadline
        // matches `dialog_timeout`, but if the task is gone the reply channel
        // closes and the service reports a failed dial, the same outcome a
        // cancelled dial produces.
        reply_rx.await.ok().flatten()
    }
}
