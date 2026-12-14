//! The byte stream used for forwarded traffic.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use f2p_proto::zstd_frame::ZstdParams;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::{control::BoxedStream, datagram::DatagramStream, zstd::ZstdDuplex};

/// Service handshakes are tiny; the protocol-wide 4 MiB cap belongs to the
/// control channel, not to every data stream a peer can open.
pub const DATA_MESSAGE_LIMIT: usize = 64 * 1024;

pub enum DataStream {
    Plain(BoxedStream),
    Zstd(Box<ZstdDuplex<BoxedStream>>),
    Datagram(Box<DatagramStream<BoxedStream>>),
}

impl DataStream {
    pub fn with_compression(stream: BoxedStream, compress: bool, params: ZstdParams) -> Self {
        if compress {
            Self::Zstd(Box::new(ZstdDuplex::new(stream, params)))
        } else {
            Self::Plain(stream)
        }
    }

    /// Switches to length-prefixed datagrams after the service handshake.
    pub fn into_datagram(self) -> Self {
        match self {
            Self::Datagram(_) => self,
            stream => Self::Datagram(Box::new(DatagramStream::new(Box::new(stream)))),
        }
    }

    pub fn set_compression_info(
        &mut self,
        side: &'static str,
        service: &str,
        peer: &str,
        protocol: &str,
    ) {
        if let Self::Zstd(stream) = self {
            stream.set_info(side, service, peer, protocol);
        }
    }
}

/// Zstd parameters from the normalized configuration.
pub fn params_from_config(config: &f2p_config::Config) -> ZstdParams {
    ZstdParams {
        level: config.common.zstd_level,
        min_size: config.common.zstd_min_size_b as usize,
        chunk_size: (config.common.zstd_chunk_size_kb as usize) * 1024,
    }
    .sanitized()
}

impl std::fmt::Debug for DataStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(_) => f.write_str("DataStream::Plain"),
            Self::Zstd(_) => f.write_str("DataStream::Zstd"),
            Self::Datagram(_) => f.write_str("DataStream::Datagram"),
        }
    }
}

impl AsyncRead for DataStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Zstd(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            Self::Datagram(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for DataStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Zstd(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            Self::Datagram(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Zstd(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            Self::Datagram(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Zstd(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            Self::Datagram(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}
