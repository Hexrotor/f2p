//! Async wrapper around the framed zstd stream.
//!
//! Frames are decoded incrementally, so a slow peer cannot make the reader
//! allocate an unbounded buffer: a frame's declared length is checked before
//! the payload is allocated.

use std::{
    io::{self, Read},
    pin::Pin,
    task::{Context, Poll, ready},
};

use f2p_proto::zstd_frame::{FLAG_COMPRESSED, ZstdParams};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Frames produced by a valid peer are at most the configured chunk size
/// (128 KiB maximum). Allow one small margin for codec overhead; a peer must
/// not reserve or expand past this before forwarding any bytes.
const MAX_STORED_FRAME: usize = 256 * 1024;
/// A compressed frame can expand; cap the decoded size as well.
const MAX_DECODED_FRAME: usize = 512 * 1024;
const READ_STEP: usize = 16 * 1024;

enum ReadState {
    Flag,
    Length { flag: u8, value: u64, shift: u32 },
    Payload { flag: u8, len: usize },
}

pub struct ZstdDuplex<S> {
    inner: S,
    params: ZstdParams,
    read_state: ReadState,
    scratch: [u8; 1],
    read_scratch: [u8; READ_STEP],
    payload: Vec<u8>,
    read_buf: Vec<u8>,
    read_pos: usize,
    write_buf: Vec<u8>,
    write_pos: usize,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    compressed: Vec<u8>,
}

impl<S> ZstdDuplex<S> {
    pub fn new(inner: S, params: ZstdParams) -> Self {
        Self {
            inner,
            params,
            read_state: ReadState::Flag,
            scratch: [0],
            read_scratch: [0; READ_STEP],
            payload: Vec::new(),
            read_buf: Vec::new(),
            read_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            compressor: None,
            compressed: Vec::new(),
        }
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S> AsyncRead for ZstdDuplex<S>
where
    S: AsyncRead + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.read_pos < this.read_buf.len() {
                let available = &this.read_buf[this.read_pos..];
                let take = available.len().min(buf.remaining());
                buf.put_slice(&available[..take]);
                this.read_pos += take;
                return Poll::Ready(Ok(()));
            }

            match this.read_state {
                ReadState::Flag => {
                    let mut one = ReadBuf::new(&mut this.scratch);
                    ready!(Pin::new(&mut this.inner).poll_read(cx, &mut one))?;
                    if one.filled().is_empty() {
                        return Poll::Ready(Ok(()));
                    }
                    let flag = this.scratch[0];
                    this.read_state = ReadState::Length {
                        flag,
                        value: 0,
                        shift: 0,
                    };
                }
                ReadState::Length {
                    flag,
                    mut value,
                    mut shift,
                } => {
                    let mut one = ReadBuf::new(&mut this.scratch);
                    ready!(Pin::new(&mut this.inner).poll_read(cx, &mut one))?;
                    if one.filled().is_empty() {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "zstd frame ended inside its length",
                        )));
                    }
                    let byte = this.scratch[0];
                    if shift >= 64 || (shift == 63 && byte > 1) {
                        return Poll::Ready(Err(invalid("zstd length overflows u64")));
                    }
                    value |= u64::from(byte & 0x7f) << shift;
                    if byte & 0x80 == 0 {
                        if value > MAX_STORED_FRAME as u64 {
                            return Poll::Ready(Err(invalid(
                                "zstd frame exceeds the local stored-size limit",
                            )));
                        }
                        this.payload.clear();
                        this.payload.reserve((value as usize).min(READ_STEP));
                        this.read_state = ReadState::Payload {
                            flag,
                            len: value as usize,
                        };
                    } else {
                        shift += 7;
                        this.read_state = ReadState::Length { flag, value, shift };
                    }
                }
                ReadState::Payload { flag, len } => {
                    if this.payload.len() < len {
                        let grow = (len - this.payload.len()).min(READ_STEP);
                        let mut chunk = ReadBuf::new(&mut this.read_scratch[..grow]);
                        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut chunk))?;
                        let filled = chunk.filled().len();
                        if filled == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "zstd payload is truncated",
                            )));
                        }
                        this.payload.extend_from_slice(&chunk.filled()[..filled]);
                        continue;
                    }

                    if flag & FLAG_COMPRESSED != 0 {
                        this.read_buf = decode_bounded(&this.payload)?;
                    } else {
                        this.read_buf = std::mem::take(&mut this.payload);
                    }
                    this.read_pos = 0;
                    this.read_state = ReadState::Flag;
                }
            }
        }
    }
}

impl<S> AsyncWrite for ZstdDuplex<S>
where
    S: AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        // A previously encoded frame that has not fully reached the socket
        // must drain before another chunk can be accepted.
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

        let chunk_len = buf.len().min(this.params.chunk_size);
        if this.compressor.is_none() {
            this.compressor = Some(
                zstd::bulk::Compressor::new(this.params.level)
                    .map_err(|error| invalid(&error.to_string()))?,
            );
        }
        let compressor = this
            .compressor
            .as_mut()
            .expect("the compressor was just initialized");
        f2p_proto::zstd_frame::encode_chunk_into(
            &buf[..chunk_len],
            &this.params,
            compressor,
            &mut this.compressed,
            &mut this.write_buf,
        )
        .map_err(|error| invalid(&error.to_string()))?;
        this.write_pos = 0;

        // Accept the chunk even if the socket is momentarily full; the frame
        // stays buffered and the next call drains it before taking new input.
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
        Poll::Ready(Ok(chunk_len))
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

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn decode_bounded(payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(payload)?;
    // A frame header can declare a window up to 128 MiB; a streaming decoder
    // sizes internal buffers from it. Valid frames here carry one 128 KiB
    // chunk, so a 256 KiB window is already generous.
    decoder.window_log_max(18)?;
    let mut decoded = Vec::new();
    decoder
        .take(MAX_DECODED_FRAME as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_DECODED_FRAME {
        return Err(invalid("zstd frame expands beyond the local limit"));
    }
    Ok(decoded)
}

fn write_zero() -> io::Error {
    io::Error::new(io::ErrorKind::WriteZero, "zstd stream accepted zero bytes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn round_trips_plain_and_compressed_chunks() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut writer = ZstdDuplex::new(a, ZstdParams::default());
        let mut reader = ZstdDuplex::new(b, ZstdParams::default());

        let plain = b"short".to_vec();
        let compressed = vec![b'a'; 8192];
        let mut expected = plain.clone();
        expected.extend_from_slice(&compressed);

        let write = async {
            writer.write_all(&plain).await.unwrap();
            writer.write_all(&compressed).await.unwrap();
            writer.shutdown().await.unwrap();
        };
        let read = async {
            let mut received = Vec::new();
            reader.read_to_end(&mut received).await.unwrap();
            received
        };
        let (_, received) = tokio::join!(write, read);
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn flush_delivers_a_buffered_frame() {
        let (a, b) = tokio::io::duplex(8);
        let mut writer = ZstdDuplex::new(a, ZstdParams::default());
        let mut reader = ZstdDuplex::new(b, ZstdParams::default());
        let payload = vec![b'x'; 100];
        let expected = payload.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let reader_task = tokio::spawn(async move {
            let mut received = vec![0u8; expected.len()];
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                reader.read_exact(&mut received),
            )
            .await
            .expect("flush did not deliver the frame")
            .unwrap();
            let _ = done_rx.await;
            received
        });
        writer.write_all(&payload).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), writer.flush())
            .await
            .expect("flush blocked")
            .unwrap();
        let _ = done_tx.send(());
        let received = reader_task.await.unwrap();
        assert_eq!(received, payload);
    }

    #[tokio::test]
    async fn rejects_a_truncated_frame() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let mut reader = ZstdDuplex::new(reader, ZstdParams::default());
        writer.write_all(&[0, 10, 1, 2]).await.unwrap();
        drop(writer);
        let mut buf = [0u8; 8];
        assert!(reader.read(&mut buf).await.is_err());
    }

    #[tokio::test]
    async fn rejects_an_oversized_declared_frame_without_allocating_it() {
        let (mut writer, reader) = tokio::io::duplex(128);
        let mut reader = ZstdDuplex::new(reader, ZstdParams::default());
        let mut frame = vec![0u8];
        f2p_proto::zstd_frame::put_uvarint(&mut frame, (MAX_STORED_FRAME as u64) + 1);
        writer.write_all(&frame).await.unwrap();
        let mut buf = [0u8; 8];
        assert!(reader.read(&mut buf).await.is_err());
    }

    #[tokio::test]
    async fn rejects_a_decompression_bomb() {
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let mut reader = ZstdDuplex::new(reader, ZstdParams::default());
        let bomb = zstd::bulk::compress(&vec![0u8; MAX_DECODED_FRAME + 1], 1).unwrap();
        let mut frame = vec![FLAG_COMPRESSED];
        f2p_proto::zstd_frame::put_uvarint(&mut frame, bomb.len() as u64);
        frame.extend_from_slice(&bomb);
        writer.write_all(&frame).await.unwrap();
        let mut buf = [0u8; 8];
        assert!(reader.read(&mut buf).await.is_err());
    }

    #[test]
    fn rejects_a_frame_with_an_oversized_window() {
        use std::io::Write as _;

        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(27).unwrap();
        encoder.write_all(&[b'x'; 64]).unwrap();
        let frame = encoder.finish().unwrap();

        let mut unlimited = zstd::stream::read::Decoder::new(&frame[..]).unwrap();
        let mut decoded = Vec::new();
        unlimited.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, vec![b'x'; 64]);

        assert!(decode_bounded(&frame).is_err());
    }
}
