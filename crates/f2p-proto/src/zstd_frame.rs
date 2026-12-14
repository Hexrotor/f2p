//! Zstd duplex framing for `/data+zstd`.
//!
//! One frame is:
//!
//! ```text
//! flag       1 byte, bit 0 = payload is zstd-compressed
//! stored_len uvarint, number of bytes that follow
//! payload    stored_len bytes
//! ```
//!
//! Frame boundaries carry no message semantics; the receiver concatenates the
//! decoded payloads into a byte stream. The writer compresses a chunk only
//! when the result, including the flag and length header, is smaller than the
//! original chunk.

#[cfg(test)]
use crate::error::Error;
use crate::error::Result;

pub const FLAG_COMPRESSED: u8 = 0x01;
pub const MAX_STORED_LEN: usize = 1 << 30;
pub const DEFAULT_LEVEL: i32 = 15;
pub const DEFAULT_MIN_SIZE: usize = 256;
pub const DEFAULT_CHUNK_SIZE: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZstdParams {
    pub level: i32,
    pub min_size: usize,
    pub chunk_size: usize,
}

impl Default for ZstdParams {
    fn default() -> Self {
        Self {
            level: DEFAULT_LEVEL,
            min_size: DEFAULT_MIN_SIZE,
            chunk_size: DEFAULT_CHUNK_SIZE,
        }
    }
}

impl ZstdParams {
    /// Applies the documented ranges and keeps `min_size` below the chunk
    /// size. The defaults are used for values that are unusable.
    pub fn sanitized(self) -> Self {
        let level = self.level.clamp(1, 20);
        let chunk_size = if self.chunk_size == 0 {
            DEFAULT_CHUNK_SIZE
        } else {
            self.chunk_size.clamp(8 * 1024, 128 * 1024)
        };
        let min_size = if self.min_size == 0 {
            DEFAULT_MIN_SIZE
        } else {
            self.min_size.clamp(32, 2048)
        };
        Self {
            level,
            min_size: min_size.min(chunk_size - 1),
            chunk_size,
        }
    }
}

/// Encodes one frame for a single chunk of at most `params.chunk_size` bytes,
/// appending it to `out`. The compressor and scratch buffer are supplied by
/// the caller so a long transfer reuses one zstd context.
pub fn encode_chunk_into(
    chunk: &[u8],
    params: &ZstdParams,
    compressor: &mut zstd::bulk::Compressor<'_>,
    compressed: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let (flag, payload): (u8, &[u8]) = if chunk.len() >= params.min_size {
        compressed.clear();
        compressed.reserve(zstd::zstd_safe::compress_bound(chunk.len()));
        compressor.compress_to_buffer(chunk, compressed)?;
        let header_len = 1 + uvarint_len(compressed.len() as u64);
        if compressed.len() + header_len < chunk.len() {
            (FLAG_COMPRESSED, compressed.as_slice())
        } else {
            (0, chunk)
        }
    } else {
        (0, chunk)
    };

    out.clear();
    out.push(flag);
    put_uvarint(out, payload.len() as u64);
    out.extend_from_slice(payload);
    Ok(())
}

/// Convenience wrapper for tests and one-shot callers.
#[cfg(test)]
pub fn encode_chunk(chunk: &[u8], params: &ZstdParams) -> Result<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(params.level)?;
    let mut compressed = Vec::new();
    let mut frame = Vec::new();
    encode_chunk_into(chunk, params, &mut compressor, &mut compressed, &mut frame)?;
    Ok(frame)
}

/// Decodes one frame from the front of `bytes`, returning the decoded payload
/// and the number of bytes consumed. Test-only: the live decoder lives in the
/// transport layer and applies the bounded allocation policy.
#[cfg(test)]
pub fn decode_frame(bytes: &[u8]) -> Result<(Vec<u8>, usize)> {
    if bytes.is_empty() {
        return Err(Error::InvalidZstd("missing flag byte"));
    }
    let flag = bytes[0];
    let (stored_len, varint_len) = get_uvarint(&bytes[1..])?;
    let stored_len = usize::try_from(stored_len)
        .map_err(|_| Error::InvalidZstd("stored length does not fit in usize"))?;
    if stored_len > MAX_STORED_LEN {
        return Err(Error::InvalidZstd("stored length exceeds the limit"));
    }
    let header = 1 + varint_len;
    let end = header
        .checked_add(stored_len)
        .ok_or(Error::InvalidZstd("stored length overflows"))?;
    if bytes.len() < end {
        return Err(Error::InvalidZstd("truncated payload"));
    }
    let payload = &bytes[header..end];
    let decoded = if flag & FLAG_COMPRESSED != 0 {
        zstd::stream::decode_all(payload).map_err(Error::Io)?
    } else {
        payload.to_vec()
    };
    Ok((decoded, end))
}

pub fn uvarint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

pub fn put_uvarint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[cfg(test)]
fn get_uvarint(bytes: &[u8]) -> Result<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (index, &byte) in bytes.iter().enumerate() {
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(Error::InvalidZstd("uvarint overflows u64"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
        shift += 7;
    }
    Err(Error::InvalidZstd("truncated uvarint"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_chunks_stay_uncompressed() {
        let params = ZstdParams::default();
        let chunk = b"short";
        let frame = encode_chunk(chunk, &params).unwrap();
        assert_eq!(frame[0], 0);
        let (decoded, consumed) = decode_frame(&frame).unwrap();
        assert_eq!(decoded, chunk);
        assert_eq!(consumed, frame.len());
    }

    #[test]
    fn repetitive_chunks_use_a_compressed_frame() {
        let params = ZstdParams::default();
        let chunk = vec![b'a'; 4096];
        let frame = encode_chunk(&chunk, &params).unwrap();
        assert_eq!(frame[0], FLAG_COMPRESSED);
        assert!(frame.len() < chunk.len() / 4);
        let (decoded, consumed) = decode_frame(&frame).unwrap();
        assert_eq!(decoded, chunk);
        assert_eq!(consumed, frame.len());
    }

    #[test]
    fn incompressible_chunks_fall_back_to_a_raw_frame() {
        let params = ZstdParams {
            min_size: 1,
            ..ZstdParams::default()
        };
        let chunk: Vec<u8> = (0..=255).collect();
        let frame = encode_chunk(&chunk, &params).unwrap();
        assert_eq!(frame[0], 0);
        assert_eq!(decode_frame(&frame).unwrap().0, chunk);
    }

    #[test]
    fn parses_two_frames_from_a_buffer() {
        let params = ZstdParams::default();
        let mut buffer = encode_chunk(b"first", &params).unwrap();
        buffer.extend_from_slice(&encode_chunk(b"second", &params).unwrap());
        let (first, used) = decode_frame(&buffer).unwrap();
        assert_eq!(first, b"first");
        let (second, used_second) = decode_frame(&buffer[used..]).unwrap();
        assert_eq!(second, b"second");
        assert_eq!(used + used_second, buffer.len());
    }

    #[test]
    fn uvarint_boundaries_match_leb128() {
        assert_eq!(uvarint_len(0), 1);
        assert_eq!(uvarint_len(127), 1);
        assert_eq!(uvarint_len(128), 2);
        assert_eq!(uvarint_len(16_383), 2);
        assert_eq!(uvarint_len(16_384), 3);
        let mut encoded = Vec::new();
        put_uvarint(&mut encoded, 300);
        assert_eq!(encoded, [0xac, 0x02]);
        assert_eq!(get_uvarint(&encoded).unwrap(), (300, 2));
    }

    #[test]
    fn rejects_truncated_and_oversized_frames() {
        assert!(decode_frame(&[]).is_err());
        assert!(decode_frame(&[0, 0x80]).is_err());
        assert!(decode_frame(&[0, 5, 1, 2]).is_err());
        let mut frame = vec![0];
        put_uvarint(&mut frame, (MAX_STORED_LEN + 1) as u64);
        assert!(decode_frame(&frame).is_err());
    }
}
