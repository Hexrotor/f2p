//! The accept side: [`InboundStream`] and the [`InboundStreams`] queue.

use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use libp2p::{Multiaddr, PeerId, StreamProtocol};
use tokio::sync::mpsc;

use crate::stream::{Stream, shared::Shared};

/// One accepted inbound stream with the facts the handlers branch on: who
/// opened it, whether the connection is relayed, and the address the
/// connection was observed at.
///
/// `observed_addr` is the connection's remote address: for an inbound
/// connection that is the peer's source address, which is exactly what the
/// AutoNAT service dials back to prove reachability.
#[derive(Debug)]
pub struct InboundStream {
    pub peer: PeerId,
    pub relayed: bool,
    pub observed_addr: Multiaddr,
    /// The local address the connection was accepted on. AutoNATv2's
    /// dial-back answers with it because that is the address the server
    /// dialled.
    pub local_addr: Multiaddr,
    pub stream: Stream,
    /// The resource-manager scope this stream was charged to. Dropping it with
    /// the stream is `Done()`, which returns the slot to the peer, transient
    /// and system scopes; without it every inbound substream would consume one
    /// permanently.
    pub(crate) _scope: Option<crate::rcmgr::StreamScope>,
}

/// The inbound queue for one protocol.
///
/// Dropping it unregisters the protocol. Registering the same protocol again
/// replaces the old queue; a later drop of the replaced handle does not remove
/// the new registration.
///
/// Streams arrive through a bounded queue; a full queue resets the new stream
/// instead of growing without bound.
#[must_use = "streams do nothing unless polled"]
pub struct InboundStreams {
    pub(crate) rx: mpsc::Receiver<InboundStream>,
    pub(crate) shared: Arc<Mutex<Shared>>,
    pub(crate) protocol: StreamProtocol,
    /// Distinguishes this registration from a later replacement of the same
    /// protocol, so dropping a stale handle cannot unregister its successor.
    pub(crate) generation: u64,
}

impl InboundStreams {
    /// Accept loop: yield each accepted stream in turn.
    pub async fn next(&mut self) -> Option<InboundStream> {
        self.rx.recv().await
    }
}

impl futures::Stream for InboundStreams {
    type Item = InboundStream;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for InboundStreams {
    fn drop(&mut self) {
        let mut shared = Shared::lock(&self.shared);
        // Only remove the entry if it is still *this* registration: a handler
        // replacement leaves the successor in place, and the replaced handle
        // must not unregister it on drop.
        if shared.generations.get(&self.protocol) == Some(&self.generation) {
            shared.inbound.remove(&self.protocol);
            shared.generations.remove(&self.protocol);
        }
    }
}
