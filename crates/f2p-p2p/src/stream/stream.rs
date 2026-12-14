//! The [`Stream`] handle: close, reset, and connection identity.

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use futures::{AsyncRead, AsyncWrite};
use libp2p::{PeerId, Stream as Libp2pStream, swarm::ConnectionId};

/// A negotiated substream plus the per-connection open count the conn manager
/// uses.
///
/// The API exposes `close_write` and `reset`; `Stream` implements
/// `AsyncWrite`, and yamux turns a drop without `poll_close` into a RST, so
/// `poll_close` is the clean close and dropping the value is its reset.
pub struct Stream {
    inner: Libp2pStream,
    /// Open-stream counts keyed by connection. The conn manager sums them
    /// over a peer's connections.
    counts: Arc<Mutex<HashMap<ConnectionId, usize>>>,
    connection_id: ConnectionId,
    /// The actor's command sender, used by [`Self::conn_info`]. `None` when
    /// no actor is attached (unit tests).
    command_tx: Option<tokio::sync::mpsc::Sender<crate::command::Command>>,
    peer: PeerId,
    /// The read state after `close()`: `close` is a close-read plus
    /// close-write, so once it ran, reads fail locally instead of waiting for
    /// the peer's FIN.
    read_closed: bool,
    /// The resource-manager scope for this stream: held for the life of the
    /// stream, and dropping it is `Done()`. The field is never read — dropping
    /// the [`Stream`] is what releases the charge — so the dead-code lint is
    /// silenced with a name that says so.
    #[allow(dead_code)]
    scope: Option<crate::rcmgr::StreamScope>,
}

impl std::fmt::Debug for Stream {
    /// Hand-written so `{:?}` prints the stream's identity, not the per-peer
    /// open counts — the shared map lists every peer this node has a stream
    /// with, which is not this stream's information to reveal.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("peer", &self.peer)
            .field("read_closed", &self.read_closed)
            .finish_non_exhaustive()
    }
}

impl Stream {
    pub(crate) fn new(
        inner: Libp2pStream,
        counts: Arc<Mutex<HashMap<ConnectionId, usize>>>,
        connection_id: ConnectionId,
        peer: PeerId,
        scope: Option<crate::rcmgr::StreamScope>,
        command_tx: Option<tokio::sync::mpsc::Sender<crate::command::Command>>,
    ) -> Self {
        *counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(connection_id)
            .or_default() += 1;
        Self {
            inner,
            counts,
            connection_id,
            command_tx,
            peer,
            read_closed: false,
            scope,
        }
    }

    /// Flush what is buffered, then half-close the write side and keep
    /// reading. The peer sees EOF and can still answer.
    ///
    /// `poll_close` is exactly that half-close: yamux sends
    /// `Frame::close_stream` and moves the local state to `SendClosed`, while
    /// reads stay possible until the peer closes its own side.
    pub async fn close_write(&mut self) -> io::Result<()> {
        use futures::AsyncWriteExt;
        AsyncWriteExt::close(&mut self.inner).await
    }

    /// Close the stream: FIN to the peer, and the local read half is
    /// abandoned without notification.
    ///
    /// [`Stream::close_write`] is the same FIN without the local read-half
    /// abandonment.
    pub async fn close(&mut self) -> io::Result<()> {
        use futures::AsyncWriteExt;
        self.read_closed = true;
        AsyncWriteExt::close(&mut self.inner).await
    }

    /// Terminate the stream immediately, discarding anything buffered in
    /// either direction. The work happens in `drop` — yamux turns a stream
    /// dropped without `poll_close` into a RST.
    pub fn reset(self) {}

    /// The remote peer of this stream.
    pub fn peer_id(&self) -> PeerId {
        self.peer
    }

    /// The connection this stream rides: remote address, relay-ness, transport
    /// and the other [`crate::ConnInfo`] fields.
    ///
    /// `None` when the connection has already closed — the stream handle can
    /// outlive it. An application that must know whether a control stream is
    /// direct should check `ConnInfo::relayed` here.
    ///
    /// The returned future is `Send + 'static`: it captures the command sender
    /// and the connection id, not `&self`, so it can be `tokio::spawn`ed while
    /// the stream stays usable.
    pub fn conn_info(
        &self,
    ) -> impl std::future::Future<Output = crate::Result<Option<crate::ConnInfo>>> + Send + 'static
    {
        let command_tx = self.command_tx.clone();
        let connection_id = self.connection_id;
        async move {
            let Some(tx) = command_tx else {
                return Ok(None);
            };
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.send(crate::command::Command::ConnInfo {
                connection_id,
                reply,
            })
            .await
            .map_err(|_| crate::Error::Closed)?;
            rx.await.map_err(|_| crate::Error::Closed)
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = counts.get_mut(&self.connection_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(&self.connection_id);
            }
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if self.read_closed {
            // The read half was closed locally, so every later read fails
            // with a reset error instead of waiting for the peer.
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream reset",
            )));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}
