//! The AutoNATv2 protobuf messages and the delimited framing both sides use.
//!
//! The vendored `libp2p-autonat` crate has the same messages, but its
//! `generated` module is `pub(crate)`, so the wire types are stated here
//! verbatim from the `.proto` definitions.

use std::io;

use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use prost::{Enumeration, Message as ProstMessage};

/// Maximum message size.
pub(crate) const MAX_MSG_SIZE: usize = 8192;

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct Message {
    #[prost(oneof = "message::Msg", tags = "1, 2, 3, 4")]
    pub msg: Option<message::Msg>,
}

pub(crate) mod message {
    // The names mirror the `.proto` message names; changing them would make
    // the wire mapping harder to check.
    #[allow(clippy::enum_variant_names)]
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Msg {
        #[prost(message, tag = "1")]
        DialRequest(super::DialRequest),
        #[prost(message, tag = "2")]
        DialResponse(super::DialResponse),
        #[prost(message, tag = "3")]
        DialDataRequest(super::DialDataRequest),
        #[prost(message, tag = "4")]
        DialDataResponse(super::DialDataResponse),
    }
}

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct DialRequest {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub addrs: Vec<Vec<u8>>,
    #[prost(fixed64, tag = "2")]
    pub nonce: u64,
}

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct DialDataRequest {
    #[prost(uint32, tag = "1")]
    pub addr_idx: u32,
    #[prost(uint64, tag = "2")]
    pub num_bytes: u64,
}

/// Response status codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
pub(crate) enum ResponseStatus {
    EInternalError = 0,
    ERequestRejected = 100,
    EDialRefused = 101,
    Ok = 200,
}

/// Dial status codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
pub(crate) enum DialStatus {
    Unused = 0,
    EDialError = 100,
    EDialBackError = 101,
    Ok = 200,
}

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct DialResponse {
    #[prost(int32, tag = "1")]
    pub status: i32,
    #[prost(uint32, tag = "2")]
    pub addr_idx: u32,
    #[prost(int32, tag = "3")]
    pub dial_status: i32,
}

impl DialResponse {
    /// The raw enum value is read as-is, so an unknown wire value stays
    /// unknown instead of being mapped to the zero variant. The callers
    /// compare against the named values directly.
    pub(crate) fn response_status(&self) -> Option<ResponseStatus> {
        ResponseStatus::try_from(self.status).ok()
    }

    pub(crate) fn raw_dial_status(&self) -> Option<DialStatus> {
        DialStatus::try_from(self.dial_status).ok()
    }
}

/// The protobuf name table for response statuses, "" for an unknown value.
pub(crate) fn response_status_name(v: i32) -> &'static str {
    match v {
        0 => "E_INTERNAL_ERROR",
        100 => "E_REQUEST_REJECTED",
        101 => "E_DIAL_REFUSED",
        200 => "OK",
        _ => "",
    }
}

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct DialDataResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct DialBack {
    #[prost(fixed64, tag = "1")]
    pub nonce: u64,
}

#[derive(Clone, PartialEq, ProstMessage)]
pub(crate) struct DialBackResponse {
    #[prost(int32, tag = "1")]
    pub status: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
pub(crate) enum DialBackStatus {
    Ok = 0,
}

/// LEB128 unsigned varint, as the delimited writer emits it.
fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// One framed write: uvarint length prefix, then the protobuf body.
pub(crate) async fn write_msg<W: AsyncWrite + Unpin, M: ProstMessage>(
    w: &mut W,
    msg: &M,
) -> io::Result<()> {
    let body = msg.encode_to_vec();
    let mut framed = Vec::with_capacity(body.len() + 10);
    put_uvarint(&mut framed, body.len() as u64);
    framed.extend_from_slice(&body);
    w.write_all(&framed).await?;
    w.flush().await
}

/// Read one delimited message body: a message larger than `max` is an error,
/// and a short read is an error.
pub(crate) async fn read_raw_msg<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> io::Result<Vec<u8>> {
    let sz = read_uvarint(r).await?;
    if sz > max as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short buffer"));
    }
    let mut buf = vec![0u8; sz as usize];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}

pub(crate) async fn read_msg<R: AsyncRead + Unpin, M: ProstMessage + Default>(
    r: &mut R,
    max: usize,
) -> io::Result<M> {
    let buf = read_raw_msg(r, max).await?;
    M::decode(&buf[..]).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Varint reader. It differs from the standard library in two ways that are
/// observable on the wire: at most **9** bytes are accepted, and a zero final
/// byte after a continuation byte is rejected as non-minimal encoding.
async fn read_uvarint<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u64> {
    let mut x: u64 = 0;
    let mut s: u32 = 0;
    loop {
        let mut byte = [0u8; 1];
        AsyncReadExt::read_exact(r, &mut byte).await?;
        let b = byte[0];
        // At most 9 bytes: a continuation byte in the 9th position
        // (`s == 56`), or any further continuation, overflows 63 bits.
        if (s == 56 && b >= 0x80) || s >= 63 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varints larger than uint63 not supported",
            ));
        }
        if b < 0x80 {
            // A zero terminal byte would be a non-minimal encoding.
            if b == 0 && s > 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "varint not minimally encoded",
                ));
            }
            return Ok(x | (u64::from(b) << s));
        }
        x |= u64::from(b & 0x7f) << s;
        s += 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uvarint_matches_expected_encoding() {
        for (v, want) in [
            (0u64, vec![0u8]),
            (1, vec![1]),
            (127, vec![0x7f]),
            (128, vec![0x80, 0x01]),
            (300, vec![0xac, 0x02]),
            (u64::MAX, vec![0xff; 9].into_iter().chain([0x01]).collect()),
        ] {
            let mut got = Vec::new();
            put_uvarint(&mut got, v);
            assert_eq!(got, want, "{v}");
        }
    }

    #[test]
    fn dial_request_round_trips() {
        let msg = Message {
            msg: Some(message::Msg::DialRequest(DialRequest {
                addrs: vec![b"/ip4/1.2.3.4/tcp/1".to_vec()],
                nonce: 42,
            })),
        };
        let body = msg.encode_to_vec();
        let back = Message::decode(&body[..]).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn enum_values_match_proto() {
        assert_eq!(ResponseStatus::EInternalError as i32, 0);
        assert_eq!(ResponseStatus::ERequestRejected as i32, 100);
        assert_eq!(ResponseStatus::EDialRefused as i32, 101);
        assert_eq!(ResponseStatus::Ok as i32, 200);
        assert_eq!(DialStatus::Unused as i32, 0);
        assert_eq!(DialStatus::EDialError as i32, 100);
        assert_eq!(DialStatus::EDialBackError as i32, 101);
        assert_eq!(DialStatus::Ok as i32, 200);
    }

    #[test]
    fn read_uvarint_matches_expected() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            async fn read(bytes: &[u8]) -> io::Result<u64> {
                let mut c = futures::io::Cursor::new(bytes);
                read_uvarint(&mut c).await
            }
            // Canonical encodings.
            assert_eq!(read(&[0x00]).await.unwrap(), 0);
            assert_eq!(read(&[0x7f]).await.unwrap(), 127);
            assert_eq!(read(&[0x80, 0x01]).await.unwrap(), 128);
            assert_eq!(read(&[0xac, 0x02]).await.unwrap(), 300);
            // A zero terminal byte after a continuation byte is non-minimal
            // and is rejected.
            assert!(read(&[0x80, 0x00]).await.is_err());
            // Nine continuation bytes overflow; at most 9 bytes total are
            // allowed.
            assert!(read(&[0x80u8; 9]).await.is_err());
            // The largest legal value ends in the 9th byte.
            let max = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
            assert_eq!(read(&max).await.unwrap(), (1 << 63) - 1);
        });
    }
}
