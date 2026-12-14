//! Datagram framing on top of the byte-oriented data stream.
//!
//! UDP forwarding must preserve message boundaries even when the transport is
//! a byte stream and the payload is split into zstd frames. Each datagram is
//! encoded as a two-byte big-endian length followed by its payload. Zero-length
//! datagrams are skipped because the stream API reserves an empty read for EOF.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const MAX_DATAGRAM: usize = u16::MAX as usize;
const READ_STEP: usize = 16 * 1024;

pub struct DatagramStream<S> {
    inner: S,
    read_buf: Vec<u8>,
    read_pos: usize,
    want_len: Option<usize>,
    length: [u8; 2],
    length_read: usize,
    scratch: [u8; READ_STEP],
    write_buf: Vec<u8>,
    write_pos: usize,
}

impl<S> DatagramStream<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            read_buf: Vec::new(),
            read_pos: 0,
            want_len: None,
            length: [0; 2],
            length_read: 0,
            scratch: [0; READ_STEP],
            write_buf: Vec::new(),
            write_pos: 0,
        }
    }
}

fn write_zero() -> io::Error {
    io::Error::new(
        io::ErrorKind::WriteZero,
        "datagram stream accepted zero bytes",
    )
}

impl<S: AsyncRead + Unpin> AsyncRead for DatagramStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.want_len.is_none() && this.read_pos < this.read_buf.len() {
                let available = &this.read_buf[this.read_pos..];
                let take = available.len().min(buf.remaining());
                buf.put_slice(&available[..take]);
                this.read_pos += take;
                return Poll::Ready(Ok(()));
            }

            match this.want_len {
                None => {
                    while this.length_read < 2 {
                        let mut one = ReadBuf::new(&mut this.scratch[..2 - this.length_read]);
                        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut one))?;
                        let filled = one.filled();
                        if filled.is_empty() {
                            if this.length_read == 0 {
                                return Poll::Ready(Ok(()));
                            }
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "datagram stream ended inside a length",
                            )));
                        }
                        this.length[this.length_read..this.length_read + filled.len()]
                            .copy_from_slice(filled);
                        this.length_read += filled.len();
                    }
                    this.length_read = 0;
                    let length = u16::from_be_bytes(this.length) as usize;
                    if length == 0 {
                        // UDP allows zero-length datagrams, but the stream
                        // API uses an empty read for EOF; skip them.
                        continue;
                    }
                    this.want_len = Some(length);
                    this.read_buf.clear();
                    this.read_pos = 0;
                    this.read_buf.reserve(length.min(READ_STEP));
                }
                Some(want) => {
                    let remaining = want - this.read_buf.len();
                    let grow = remaining.min(READ_STEP);
                    let mut chunk = ReadBuf::new(&mut this.scratch[..grow]);
                    ready!(Pin::new(&mut this.inner).poll_read(cx, &mut chunk))?;
                    let filled = chunk.filled();
                    if filled.is_empty() {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "datagram payload is truncated",
                        )));
                    }
                    this.read_buf.extend_from_slice(filled);
                    if this.read_buf.len() == want {
                        this.want_len = None;
                        this.length_read = 0;
                        // The loop returns the buffered datagram next round.
                    }
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for DatagramStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        while this.write_pos < this.write_buf.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                Poll::Ready(Ok(written)) => this.write_pos += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        this.write_buf.clear();
        this.write_pos = 0;

        let take = buf.len().min(MAX_DATAGRAM);
        let length = (take as u16).to_be_bytes();
        this.write_buf.extend_from_slice(&length);
        this.write_buf.extend_from_slice(&buf[..take]);

        while this.write_pos < this.write_buf.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                Poll::Ready(Ok(written)) => this.write_pos += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => break,
            }
        }
        if this.write_pos == this.write_buf.len() {
            this.write_buf.clear();
            this.write_pos = 0;
        }
        Poll::Ready(Ok(take))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while this.write_pos < this.write_buf.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                Poll::Ready(Ok(written)) => this.write_pos += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        this.write_buf.clear();
        this.write_pos = 0;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn datagrams_keep_their_boundaries() {
        let (a, b) = tokio::io::duplex(1024);
        let mut writer = DatagramStream::new(a);
        let mut reader = DatagramStream::new(b);

        let first = vec![b'a'; 100];
        let second = vec![b'b'; 200];
        let write = async {
            writer.write_all(&first).await.unwrap();
            writer.write_all(&second).await.unwrap();
            writer.shutdown().await.unwrap();
        };
        let read = async {
            let mut one = [0u8; 256];
            let n = reader.read(&mut one).await.unwrap();
            let first = one[..n].to_vec();
            let n = reader.read(&mut one).await.unwrap();
            let second = one[..n].to_vec();
            (first, second)
        };
        let (_, (first_read, second_read)) = tokio::join!(write, read);
        assert_eq!(first_read, first);
        assert_eq!(second_read, second);
    }

    #[tokio::test]
    async fn a_large_datagram_round_trips() {
        let (a, b) = tokio::io::duplex(65536);
        let mut writer = DatagramStream::new(a);
        let mut reader = DatagramStream::new(b);
        let payload = vec![b'x'; 60_000];
        let expected = payload.clone();
        let write = async {
            writer.write_all(&payload).await.unwrap();
            writer.shutdown().await.unwrap();
        };
        let read = async {
            let mut received = vec![0u8; 65_535];
            let n = reader.read(&mut received).await.unwrap();
            received.truncate(n);
            received
        };
        let (_, received) = tokio::join!(write, read);
        assert_eq!(received, expected);
    }
}
