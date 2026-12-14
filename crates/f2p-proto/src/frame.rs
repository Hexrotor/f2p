//! Length-prefixed protobuf framing.
//!
//! Each message is a 4-byte big-endian body length followed by the protobuf
//! body. A zero-length body is a valid empty message. The read side rejects a
//! body larger than [`MAX_MESSAGE_SIZE`] before
//! allocating it.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::{
    MAX_MESSAGE_SIZE, UnifiedMessage,
    error::{Error, Result},
};

/// Encodes one message, including its 4-byte length prefix.
pub fn encode_message(message: &UnifiedMessage) -> Result<Vec<u8>> {
    let body = Zeroizing::new(prost::Message::encode_to_vec(message));
    if body.len() > MAX_MESSAGE_SIZE {
        return Err(Error::MessageTooLarge {
            size: body.len(),
            limit: MAX_MESSAGE_SIZE,
        });
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body.as_slice());
    Ok(frame)
}

/// Decodes exactly one complete frame. Trailing bytes are an error so a caller
/// cannot silently treat two frames as one.
pub fn decode_message(frame: &[u8]) -> Result<UnifiedMessage> {
    if frame.len() < 4 {
        return Err(Error::Truncated {
            declared: 4,
            available: frame.len(),
        });
    }
    let declared = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    if declared > MAX_MESSAGE_SIZE {
        return Err(Error::MessageTooLarge {
            size: declared,
            limit: MAX_MESSAGE_SIZE,
        });
    }
    let available = frame.len() - 4;
    if available < declared {
        return Err(Error::Truncated {
            declared,
            available,
        });
    }
    if available > declared {
        return Err(Error::TrailingBytes);
    }
    decode_body(&frame[4..])
}

/// Reads one frame from an async stream.
pub async fn read_message<R>(reader: &mut R) -> Result<UnifiedMessage>
where
    R: AsyncRead + Unpin,
{
    read_message_limited(reader, MAX_MESSAGE_SIZE).await
}

/// Reads one frame, rejecting a declared body larger than `limit`. Callers
/// that expect only small handshake messages can keep peer-controlled
/// allocations far below the protocol-wide 4 MiB cap.
pub async fn read_message_limited<R>(reader: &mut R, limit: usize) -> Result<UnifiedMessage>
where
    R: AsyncRead + Unpin,
{
    let limit = limit.min(MAX_MESSAGE_SIZE);
    let mut length = [0u8; 4];
    reader.read_exact(&mut length).await?;
    let declared = u32::from_be_bytes(length) as usize;
    if declared > limit {
        return Err(Error::MessageTooLarge {
            size: declared,
            limit,
        });
    }
    if declared == 0 {
        return Ok(UnifiedMessage::default());
    }
    let mut body = Zeroizing::new(Vec::with_capacity(declared.min(64 * 1024)));
    let mut chunk = Zeroizing::new([0u8; 16 * 1024]);
    while body.len() < declared {
        let want = (declared - body.len()).min(chunk.len());
        let read = reader.read(&mut chunk[..want]).await?;
        if read == 0 {
            return Err(Error::Truncated {
                declared,
                available: body.len(),
            });
        }
        body.extend_from_slice(&chunk[..read]);
    }
    decode_body(body.as_slice())
}

/// Writes one frame to an async stream. The caller decides when to flush.
pub async fn write_message<W>(writer: &mut W, message: &UnifiedMessage) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let body = Zeroizing::new(prost::Message::encode_to_vec(message));
    if body.len() > MAX_MESSAGE_SIZE {
        return Err(Error::MessageTooLarge {
            size: body.len(),
            limit: MAX_MESSAGE_SIZE,
        });
    }
    writer.write_all(&(body.len() as u32).to_be_bytes()).await?;
    writer.write_all(body.as_slice()).await?;
    Ok(())
}

fn decode_body(body: &[u8]) -> Result<UnifiedMessage> {
    if body.is_empty() {
        Ok(UnifiedMessage::default())
    } else {
        Ok(prost::Message::decode(body)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MessageType, pb::UnifiedMessage};

    fn auth_request() -> UnifiedMessage {
        UnifiedMessage {
            r#type: MessageType::AuthRequest as i32,
            password: "pw".into(),
            ttl_ms: 30_000,
            ..UnifiedMessage::default()
        }
    }

    #[test]
    fn round_trips_a_message() {
        let message = auth_request();
        let frame = encode_message(&message).unwrap();
        assert_eq!(&frame[..4], &[0, 0, 0, 10]);
        assert_eq!(decode_message(&frame).unwrap(), message);
    }

    #[test]
    fn empty_body_is_the_default_message() {
        let message = decode_message(&[0, 0, 0, 0]).unwrap();
        assert_eq!(message, UnifiedMessage::default());
    }

    #[test]
    fn rejects_an_oversized_body_before_reading_it() {
        let frame = [0x00, 0x40, 0x00, 0x01]; // 4 MiB + 1
        assert!(matches!(
            decode_message(&frame),
            Err(Error::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn rejects_a_truncated_body() {
        let frame = [0, 0, 0, 4, 0x08];
        assert!(matches!(
            decode_message(&frame),
            Err(Error::Truncated {
                declared: 4,
                available: 1
            })
        ));
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut frame = encode_message(&auth_request()).unwrap();
        frame.push(0);
        assert!(matches!(decode_message(&frame), Err(Error::TrailingBytes)));
    }

    #[test]
    fn rejects_an_oversized_outgoing_message() {
        let message = UnifiedMessage {
            password: "x".repeat(MAX_MESSAGE_SIZE),
            ..UnifiedMessage::default()
        };
        assert!(matches!(
            encode_message(&message),
            Err(Error::MessageTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn async_round_trip() {
        let (mut client, mut server) = tokio::io::duplex(64);
        let message = auth_request();
        write_message(&mut client, &message).await.unwrap();
        let decoded = read_message(&mut server).await.unwrap();
        assert_eq!(decoded, message);
    }

    #[tokio::test]
    async fn a_limited_read_rejects_a_larger_declared_body() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client.write_all(&[0, 0, 1, 0]).await.unwrap(); // 256 bytes
        assert!(matches!(
            read_message_limited(&mut server, 64).await,
            Err(Error::MessageTooLarge { limit: 64, .. })
        ));
    }
}
