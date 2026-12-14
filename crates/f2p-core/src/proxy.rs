//! Bidirectional copy with an idle deadline.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split},
    time::{Instant, sleep},
};
use tokio_util::sync::CancellationToken;

pub const TCP_BUFFER_SIZE: usize = 32 * 1024;
pub const UDP_BUFFER_SIZE: usize = u16::MAX as usize;
const IDLE_CHECK: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Copies both directions until one side finishes, either side errors, or no
/// byte moves for `idle`. An idle duration of zero disables the deadline.
pub async fn copy_bidirectional_idle<A, B>(
    a: A,
    b: B,
    idle: Duration,
    buffer_size: usize,
) -> std::io::Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (a_read, a_write) = split(a);
    let (b_read, b_write) = split(b);
    let last_activity = Arc::new(AtomicU64::new(0));
    let cancel = CancellationToken::new();

    let a_to_b = copy_one(
        a_read,
        b_write,
        last_activity.clone(),
        cancel.clone(),
        buffer_size,
    );
    let b_to_a = copy_one(
        b_read,
        a_write,
        last_activity.clone(),
        cancel.clone(),
        buffer_size,
    );
    let watcher = watch_idle(last_activity, idle, cancel.clone());

    tokio::pin!(a_to_b);
    tokio::pin!(b_to_a);
    tokio::pin!(watcher);

    let mut a_done = false;
    let mut b_done = false;
    loop {
        tokio::select! {
            result = &mut a_to_b, if !a_done => match result {
                Ok(()) => a_done = true,
                Err(error) => {
                    cancel.cancel();
                    return Err(error);
                }
            },
            result = &mut b_to_a, if !b_done => match result {
                Ok(()) => b_done = true,
                Err(error) => {
                    cancel.cancel();
                    return Err(error);
                }
            },
            _ = &mut watcher => {
                cancel.cancel();
                return Ok(());
            }
        }
        if a_done && b_done {
            cancel.cancel();
            return Ok(());
        }
    }
}

async fn copy_one<R, W>(
    mut reader: R,
    mut writer: W,
    last_activity: Arc<AtomicU64>,
    cancel: CancellationToken,
    buffer_size: usize,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let started = Instant::now();
    let mut buffer = vec![0u8; buffer_size];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            read = reader.read(&mut buffer) => {
                let read = read?;
                if read == 0 {
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = writer.shutdown() => {}
                    }
                    return Ok(());
                }
                mark(&last_activity, started);
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    result = tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&buffer[..read])) => {
                        match result {
                            Ok(result) => result?,
                            Err(_) => return Err(write_timeout()),
                        }
                    }
                }
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    result = tokio::time::timeout(WRITE_TIMEOUT, writer.flush()) => {
                        match result {
                            Ok(result) => result?,
                            Err(_) => return Err(write_timeout()),
                        }
                    }
                }
                mark(&last_activity, started);
            }
        }
    }
}

fn write_timeout() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "forwarded write stalled")
}

async fn watch_idle(last_activity: Arc<AtomicU64>, idle: Duration, cancel: CancellationToken) {
    if idle.is_zero() {
        cancel.cancelled().await;
        return;
    }
    let idle_ms = idle.as_millis() as u64;
    let started = Instant::now();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = sleep(IDLE_CHECK) => {
                let last = last_activity.load(Ordering::Relaxed);
                let now = started.elapsed().as_millis() as u64;
                if now.saturating_sub(last) >= idle_ms {
                    cancel.cancel();
                    return;
                }
            }
        }
    }
}

fn mark(last_activity: &AtomicU64, started: Instant) {
    last_activity.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn copies_in_both_directions() {
        let (mut left, left_peer) = tokio::io::duplex(1024);
        let (mut right, right_peer) = tokio::io::duplex(1024);

        let proxy = copy_bidirectional_idle(
            left_peer,
            right_peer,
            Duration::from_secs(30),
            TCP_BUFFER_SIZE,
        );
        let left_task = async {
            left.write_all(b"ping").await.unwrap();
            let mut buffer = [0u8; 4];
            left.read_exact(&mut buffer).await.unwrap();
            assert_eq!(&buffer, b"pong");
            left.write_all(b"done").await.unwrap();
            left.shutdown().await.unwrap();
        };
        let right_task = async {
            let mut buffer = [0u8; 4];
            right.read_exact(&mut buffer).await.unwrap();
            assert_eq!(&buffer, b"ping");
            right.write_all(b"pong").await.unwrap();
            right.read_exact(&mut buffer).await.unwrap();
            assert_eq!(&buffer, b"done");
            right.shutdown().await.unwrap();
        };
        let (result, _, _) = tokio::join!(proxy, left_task, right_task);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_half_closed_writer_still_receives_the_response() {
        let (mut left, left_peer) = tokio::io::duplex(1024);
        let (mut right, right_peer) = tokio::io::duplex(1024);
        let proxy = copy_bidirectional_idle(
            left_peer,
            right_peer,
            Duration::from_secs(5),
            TCP_BUFFER_SIZE,
        );

        let client = async {
            left.write_all(b"ping").await.unwrap();
            left.shutdown().await.unwrap();
            let mut reply = [0u8; 4];
            tokio::time::timeout(Duration::from_secs(2), left.read_exact(&mut reply))
                .await
                .expect("the response was dropped after half-close")
                .unwrap();
            assert_eq!(&reply, b"pong");
        };
        let server = async {
            let mut request = [0u8; 4];
            right.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"ping");
            right.write_all(b"pong").await.unwrap();
            right.shutdown().await.unwrap();
        };
        let (result, (), ()) = tokio::join!(proxy, client, server);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn idle_connections_are_closed() {
        let (_left, left_peer) = tokio::io::duplex(1024);
        let (_right, right_peer) = tokio::io::duplex(1024);
        let result = copy_bidirectional_idle(
            left_peer,
            right_peer,
            Duration::from_millis(50),
            TCP_BUFFER_SIZE,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_stalled_writer_does_not_hold_the_idle_shutdown() {
        let (_left_peer, left) = tokio::io::duplex(1);
        let (mut right_peer, right) = tokio::io::duplex(1024);
        let proxy =
            copy_bidirectional_idle(left, right, Duration::from_millis(50), TCP_BUFFER_SIZE);
        let writer = async {
            let _ = right_peer.write_all(&[7u8; 64]).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        let (result, ()) = tokio::join!(proxy, writer);
        assert!(result.is_ok());
    }
}
