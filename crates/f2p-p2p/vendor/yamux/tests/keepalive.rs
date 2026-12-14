//! go-yamux's idle keep-alive (`EnableKeepAlive`, default 30 s) sends a PING
//! control frame and closes the connection when the PONG is late
//! (`session.go:445-471`, `:730-734`). These tests pin the two halves: a PING
//! is emitted on an idle connection, and a missing PONG closes it.

use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::io::{AsyncRead, AsyncWrite};
use tokio_util::compat::TokioAsyncReadCompatExt;
use yamux::{Config, Connection, Mode};

/// Counts bytes written by the muxer, so an idle connection's PING frame is
/// observable without reaching into the crate's internals.
struct Counting<S> {
    inner: S,
    written: Arc<AtomicUsize>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Counting<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counting<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = futures::ready!(Pin::new(&mut self.inner).poll_write(cx, buf))?;
        self.written.fetch_add(n, Ordering::Relaxed);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

async fn drive<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(mut conn: Connection<T>) {
    loop {
        match futures::future::poll_fn(|cx| conn.poll_next_inbound(cx)).await {
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return,
        }
    }
}

#[tokio::test]
async fn an_idle_connection_sends_keepalive_pings() {
    let (a, b) = tokio::io::duplex(4096);
    let client_written = Arc::new(AtomicUsize::new(0));
    let a = Counting {
        inner: a.compat(),
        written: client_written.clone(),
    };
    let b = Counting {
        inner: b.compat(),
        written: Arc::new(AtomicUsize::new(0)),
    };

    let mut cfg = Config::default();
    cfg.set_keep_alive_interval(Some(Duration::from_millis(50)));
    cfg.set_keep_alive_timeout(Duration::from_secs(1));

    let client = Connection::new(a, cfg, Mode::Client);
    let server = Connection::new(b, Config::default(), Mode::Server);
    let client_task = tokio::spawn(drive(client));
    let server_task = tokio::spawn(drive(server));

    tokio::time::sleep(Duration::from_millis(300)).await;
    let written = client_written.load(Ordering::Relaxed);
    // The first poll sends the RTT measurement ping (12 bytes) and the peer
    // answers it. The keep-alive interval then adds at least one more PING on
    // the idle connection; a single ping's worth of bytes would only prove the
    // RTT sample, not the keep-alive.
    assert!(
        written >= 24,
        "an idle connection must emit keep-alive PINGs, wrote {written} bytes"
    );

    client_task.abort();
    server_task.abort();
}

#[tokio::test]
async fn disabled_keepalive_does_not_close_an_idle_connection() {
    let (a, mut peer) = tokio::io::duplex(4096);
    let mut cfg = Config::default();
    cfg.set_keep_alive_interval(None);

    let mut client = Connection::new(a.compat(), cfg, Mode::Client);

    // The peer never answers the initial RTT ping either; with keep-alive
    // disabled that is not a reason to close.
    let drain = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok(n) = tokio::io::AsyncReadExt::read(&mut peer, &mut buf).await {
            if n == 0 {
                break;
            }
        }
    });

    let result = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            match futures::future::poll_fn(|cx| client.poll_next_inbound(cx)).await {
                Some(Ok(_)) => {}
                Some(Err(e)) => return e,
                None => panic!("connection closed without an error"),
            }
        }
    })
    .await;

    assert!(
        result.is_err(),
        "keep-alive disabled must leave the idle connection open"
    );

    drain.abort();
}

#[tokio::test]
async fn a_missing_pong_closes_the_connection() {
    let (a, mut peer) = tokio::io::duplex(4096);
    let mut cfg = Config::default();
    cfg.set_keep_alive_interval(Some(Duration::from_millis(50)));
    cfg.set_keep_alive_timeout(Duration::from_millis(100));

    let mut client = Connection::new(a.compat(), cfg, Mode::Client);

    // The peer reads (so the PING is not blocked by backpressure) but never
    // answers it.
    let drain = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok(n) = tokio::io::AsyncReadExt::read(&mut peer, &mut buf).await {
            if n == 0 {
                break;
            }
        }
    });

    let error = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match futures::future::poll_fn(|cx| client.poll_next_inbound(cx)).await {
                Some(Ok(_)) => {}
                Some(Err(e)) => return e,
                None => panic!("connection closed without an error"),
            }
        }
    })
    .await
    .expect("the keep-alive timeout fires");

    assert!(
        matches!(error, yamux::ConnectionError::KeepAliveTimeout),
        "expected a keep-alive timeout, got {error:?}"
    );

    drain.abort();
}
