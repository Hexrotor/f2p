//! The throwaway swarm AutoNATv2 dials back from.
//!
//! A whole second host is built here — fresh ed25519 identity, empty
//! in-memory peerstore, no identify, no listeners, no dial ranking delay,
//! read-only black-hole detector — for one reason: each dial-back adds the
//! temp address, dials, and then removes the peer and its addresses again. On
//! the main host that cleanup would tear down connections the node needs.
//!
//! The swarm carries [`crate::stream::RawStreams`] purely as the substream
//! negotiator: [`crate::Stream`] can only be produced through a connection
//! handler, and `RawStreams` is the node's existing mechanism for
//! `SetStreamHandler`-style protocols.

use std::{collections::HashMap, time::Duration};

use futures::future::BoxFuture;
use libp2p::{
    Multiaddr, PeerId, Swarm,
    identity::Keypair,
    swarm::{
        ConnectionId, SwarmEvent,
        dial_opts::{DialOpts, PeerCondition},
    },
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    autonat_v2::{DIAL_BACK_PROTOCOL, DIAL_BACK_STREAM_TIMEOUT, proto},
    stream::RawStreams,
};

/// The dial-back outcome: `DialErr` when the connection fails, `DialBackErr`
/// when the dial-back stream does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialBackStatus {
    DialErr,
    DialBackErr,
    Ok,
}

/// One dial-back. The dial is forced to be direct and allocates a new port,
/// so the check cannot be answered by the very connection the request arrived
/// on.
pub(crate) struct DialBackRequest {
    pub peer: PeerId,
    pub addr: Multiaddr,
    pub nonce: u64,
    pub reply: oneshot::Sender<DialBackStatus>,
}

/// The dialer swarm: same transports and security as the main host,
/// throwaway identity and peerstore.
///
/// The main host's behaviours (`ConnectionGater`, `Reporter`,
/// `ResourceManager`) are not configured anywhere in this crate, so there is
/// nothing to copy. The dialer applies no ranking delay to dials.
pub(crate) fn build() -> crate::Result<Swarm<RawStreams>> {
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
        // `RawStreams` implements `NetworkBehaviour`, so `with_behaviour`
        // returns `Result<_, Infallible>`.
        .with_behaviour(|_| RawStreams::new())
        .expect("infallible: RawStreams is a NetworkBehaviour")
        .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(60 * 30)))
        .build();
    Ok(swarm)
}

struct Pending {
    req: DialBackRequest,
}

/// The dialer task. Each request dials with a freshly allocated port, opens
/// `DialBackProtocol`, exchanges the nonce, and closes the connection.
///
/// The peerstore half of the cleanup needs no equivalent: the dialer has an
/// empty peerstore and every dial carries its address through
/// `DialOpts::addresses`, so nothing survives the connection anyway.
pub(crate) fn spawn(
    mut swarm: Swarm<RawStreams>,
    mut rx: mpsc::Receiver<DialBackRequest>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut attempts: HashMap<ConnectionId, Pending> = HashMap::new();
        // Stream I/O does not need the swarm, but negotiation does: the reply
        // future is polled next to the swarm so the handler can make progress.
        let mut streams: futures::stream::FuturesUnordered<
            BoxFuture<'static, (ConnectionId, PeerId, DialBackStatus)>,
        > = futures::stream::FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                Some(req) = rx.recv() => {
                    // Carry the address for this one dial and connect; the
                    // address is not stored in the peerstore.
                    let opts = DialOpts::peer_id(req.peer)
                        .condition(PeerCondition::Always)
                        .addresses(vec![req.addr.clone()])
                        .allocate_new_port()
                        .build();
                    let conn_id = opts.connection_id();
                    match swarm.dial(opts) {
                        Ok(()) => {
                            attempts.insert(conn_id, Pending { req });
                        }
                        Err(_) => {
                            let _ = req.reply.send(DialBackStatus::DialErr);
                        }
                    }
                }
                Some((conn_id, peer, status)) = futures::StreamExt::next(&mut streams) => {
                    swarm.close_connection(conn_id);
                    let _ = swarm.disconnect_peer_id(peer);
                    if let Some(Pending { req, .. }) = attempts.remove(&conn_id) {
                        let _ = req.reply.send(status);
                    }
                }
                event = futures::StreamExt::select_next_some(&mut swarm) => {
                    match event {
                        SwarmEvent::ConnectionEstablished { connection_id, peer_id, .. } => {
                            let Some(Pending { req, .. }) = attempts.get_mut(&connection_id) else {
                                continue;
                            };
                            // The requester gives up after
                            // `DIAL_BACK_DIAL_TIMEOUT`; the swarm-level dial
                            // can outlive that wait. Once the reply handle is
                            // gone there is no one to report to, so tear the
                            // connection down instead of speaking the
                            // dial-back protocol.
                            if req.reply.is_closed() {
                                attempts.remove(&connection_id);
                                swarm.close_connection(connection_id);
                                let _ = swarm.disconnect_peer_id(peer_id);
                                continue;
                            }
                            let nonce = req.nonce;
                            let (tx, rx_reply) = oneshot::channel();
                            // Open the dial-back stream to the peer.
                            swarm.behaviour_mut().request_open(
                                peer_id,
                                libp2p::swarm::StreamProtocol::new(DIAL_BACK_PROTOCOL),
                                true,
                                DIAL_BACK_STREAM_TIMEOUT,
                                tx,
                            );
                            streams.push(Box::pin(async move {
                                let status = match rx_reply.await {
                                    Ok(Ok(stream)) => {
                                        perform_dial_back(stream, nonce).await
                                    }
                                    _ => DialBackStatus::DialBackErr,
                                };
                                (connection_id, peer_id, status)
                            }));
                        }
                        SwarmEvent::OutgoingConnectionError { connection_id, .. } => {
                            // The connection failed: report `E_DIAL_ERROR`.
                            if let Some(Pending { req, .. }) = attempts.remove(&connection_id) {
                                let _ = req.reply.send(DialBackStatus::DialErr);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for (_, Pending { req, .. }) in attempts.drain() {
            let _ = req.reply.send(DialBackStatus::DialErr);
        }
    });
}

/// The write-nonce / half-close / read-one-byte exchange:
///
/// The write is the only step whose error is checked; the half-close's and
/// the read's errors are discarded, and the reply itself is ignored: delivery
/// of the `DialBack` message is what the read proves. Only a failed write maps
/// to `E_DIAL_BACK_ERROR`.
async fn perform_dial_back(stream: crate::Stream, nonce: u64) -> DialBackStatus {
    use futures::{AsyncReadExt, AsyncWriteExt};
    let mut stream = stream;
    // This deadline bounds the write as well as the read.
    let deadline = tokio::time::Instant::now() + DIAL_BACK_STREAM_TIMEOUT;
    let write = tokio::time::timeout_at(
        deadline,
        proto::write_msg(&mut stream, &proto::DialBack { nonce }),
    )
    .await;
    if !matches!(write, Ok(Ok(()))) {
        return DialBackStatus::DialBackErr;
    }
    // Flush and half-close the write side; the error is ignored.
    let _ = tokio::time::timeout_at(deadline, AsyncWriteExt::close(&mut stream)).await;
    let mut byte = [0u8; 1];
    // A **second** 5 s deadline is set right before the read, so the read
    // gets a fresh budget rather than whatever is left of the write's.
    let _ = tokio::time::timeout(DIAL_BACK_STREAM_TIMEOUT, stream.read(&mut byte)).await;
    DialBackStatus::Ok
}
