//! Message-oriented control channel.
//!
//! Reads run in a dedicated task. A caller can therefore apply a timeout to
//! `recv` without cancelling a partially read frame: the task keeps framing
//! messages in the background and the timeout only abandons the queue wait.

use std::time::Duration;

use f2p_proto::{UnifiedMessage, read_message_limited, write_message};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, WriteHalf, split},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};

use crate::error::{Error, Result};

/// The stream traits a control channel can be built on.
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub type BoxedStream = Box<dyn AsyncStream>;

const READER_QUEUE: usize = 8;
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Control messages are authentication, service and heartbeat records; 64 KiB
/// is far above any valid message and keeps unauthenticated readers bounded.
pub(crate) const MAX_CONTROL_MESSAGE: usize = 64 * 1024;

pub struct ControlStream {
    writer: WriteHalf<BoxedStream>,
    messages: mpsc::Receiver<Result<UnifiedMessage>>,
    reader: JoinHandle<()>,
}

impl std::fmt::Debug for ControlStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlStream").finish_non_exhaustive()
    }
}

impl ControlStream {
    pub fn new<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_boxed(Box::new(stream))
    }

    pub fn from_boxed(stream: BoxedStream) -> Self {
        let (mut reader, writer) = split(stream);
        let (sender, messages) = mpsc::channel(READER_QUEUE);
        let reader = tokio::spawn(async move {
            loop {
                match read_message_limited(&mut reader, MAX_CONTROL_MESSAGE).await {
                    Ok(message) => {
                        if sender.send(Ok(message)).await.is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(Error::Wire(error))).await;
                        break;
                    }
                }
            }
        });
        Self {
            writer,
            messages,
            reader,
        }
    }

    pub async fn send(&mut self, message: &UnifiedMessage) -> Result<()> {
        tokio::time::timeout(WRITE_TIMEOUT, async {
            write_message(&mut self.writer, message).await?;
            self.writer.flush().await?;
            Ok::<(), Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("control write"))??;
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<UnifiedMessage> {
        match self.messages.recv().await {
            Some(message) => message,
            None => Err(Error::ControlClosed("a control message")),
        }
    }

    /// Waits for a message. A timeout does not disturb the reader task, so the
    /// next call continues at the frame boundary.
    pub async fn recv_timeout(&mut self, duration: Duration) -> Result<Option<UnifiedMessage>> {
        match timeout(duration, self.messages.recv()).await {
            Ok(Some(message)) => message.map(Some),
            Ok(None) => Err(Error::ControlClosed("a control message")),
            Err(_) => Ok(None),
        }
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        tokio::time::timeout(WRITE_TIMEOUT, self.writer.shutdown())
            .await
            .map_err(|_| Error::Timeout("control shutdown"))??;
        Ok(())
    }
}

impl Drop for ControlStream {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2p_proto::MessageType;

    fn message(text: &str) -> UnifiedMessage {
        UnifiedMessage {
            r#type: MessageType::Heartbeat as i32,
            message: text.into(),
            ttl_ms: f2p_proto::DEFAULT_TTL_MS,
            ..UnifiedMessage::default()
        }
    }

    #[tokio::test]
    async fn messages_round_trip_through_the_reader_task() {
        let (a, b) = tokio::io::duplex(1024);
        let mut a = ControlStream::new(a);
        let mut b = ControlStream::new(b);
        a.send(&message("hello")).await.unwrap();
        assert_eq!(b.recv().await.unwrap().message, "hello");
    }

    #[tokio::test]
    async fn a_timeout_does_not_lose_the_next_frame() {
        let (a, b) = tokio::io::duplex(1024);
        let mut a = ControlStream::new(a);
        let mut b = ControlStream::new(b);

        assert!(
            b.recv_timeout(Duration::from_millis(20))
                .await
                .unwrap()
                .is_none()
        );

        a.send(&message("first")).await.unwrap();
        a.send(&message("second")).await.unwrap();
        assert_eq!(b.recv().await.unwrap().message, "first");
        assert_eq!(b.recv().await.unwrap().message, "second");
    }

    #[tokio::test]
    async fn a_closed_peer_ends_the_channel() {
        let (a, b) = tokio::io::duplex(1024);
        let mut b = ControlStream::new(b);
        drop(a);
        assert!(matches!(
            b.recv().await,
            Err(Error::ControlClosed(_)) | Err(Error::Wire(_))
        ));
    }
}
