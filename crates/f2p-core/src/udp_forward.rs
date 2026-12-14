//! Client-side UDP demultiplexing.
//!
//! One bound socket serves every remote endpoint. Each endpoint gets a
//! dedicated data stream and a bounded queue; a full queue drops datagrams,
//! which is the correct failure mode for UDP.

use std::{
    collections::HashMap,
    io::ErrorKind,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use f2p_config::LocalServiceConfig;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    sync::{Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep_until},
};

use crate::client::{CurrentSession, Session};

const SESSION_IDLE: Duration = Duration::from_secs(60);
const QUEUE_DEPTH: usize = 32;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const MAX_DATAGRAM: usize = 65_535;
const MAX_SESSIONS: usize = 256;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const RETRY_DEADLINE: Duration = Duration::from_secs(30);

struct UdpSession {
    id: u64,
    sender: mpsc::Sender<QueuedDatagram>,
    session: Arc<Session>,
}

struct QueuedDatagram {
    data: Vec<u8>,
    queued: Arc<AtomicUsize>,
}

impl Drop for QueuedDatagram {
    fn drop(&mut self) {
        self.queued.fetch_sub(self.data.len(), Ordering::Relaxed);
    }
}

struct SessionTask {
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    service: LocalServiceConfig,
    session: Arc<Session>,
    sessions: Arc<Mutex<HashMap<SocketAddr, UdpSession>>>,
    _permit: tokio::sync::OwnedSemaphorePermit,
    id: u64,
}

pub(crate) fn spawn_udp_listener(
    socket: UdpSocket,
    service: LocalServiceConfig,
    current: CurrentSession,
    cancel: tokio_util::sync::CancellationToken,
    limit: Arc<Semaphore>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let socket = Arc::new(socket);
        let sessions: Arc<Mutex<HashMap<SocketAddr, UdpSession>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let next_id = Arc::new(AtomicU64::new(1));
        let queued = Arc::new(AtomicUsize::new(0));
        let mut buffer = vec![0u8; MAX_DATAGRAM];
        let mut session_tasks = JoinSet::new();

        loop {
            let received = tokio::select! {
                _ = cancel.cancelled() => break,
                Some(_) = session_tasks.join_next(), if !session_tasks.is_empty() => continue,
                received = socket.recv_from(&mut buffer) => received,
            };
            let (length, remote) = match received {
                Ok(value) => value,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionRefused
                            | ErrorKind::Interrupted
                            | ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "local UDP receive failed");
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                    continue;
                }
            };
            let Some(session) = current.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                continue;
            };

            let existing = {
                let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
                match map.get(&remote) {
                    Some(entry) if Arc::ptr_eq(&entry.session, &session) => {
                        Some(entry.sender.clone())
                    }
                    Some(_) => {
                        map.remove(&remote);
                        None
                    }
                    None => None,
                }
            };
            let sender = match existing {
                Some(sender) => sender,
                None => {
                    if sessions.lock().unwrap_or_else(|e| e.into_inner()).len() >= MAX_SESSIONS {
                        continue;
                    }
                    let Ok(permit) = limit.clone().try_acquire_owned() else {
                        continue;
                    };
                    let id = next_id.fetch_add(1, Ordering::Relaxed);
                    let (sender, receiver) = mpsc::channel(QUEUE_DEPTH);
                    sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(
                        remote,
                        UdpSession {
                            id,
                            sender: sender.clone(),
                            session: session.clone(),
                        },
                    );
                    session_tasks.spawn(run_session(
                        SessionTask {
                            socket: socket.clone(),
                            remote,
                            service: service.clone(),
                            session,
                            sessions: sessions.clone(),
                            _permit: permit,
                            id,
                        },
                        receiver,
                    ));
                    sender
                }
            };
            // Bound the memory held by queued datagrams across all sessions.
            // A full queue or an exhausted byte budget drops the newest
            // datagram, which is the right failure mode for UDP.
            let already = queued.fetch_add(length, Ordering::Relaxed);
            if already + length > MAX_QUEUED_BYTES {
                queued.fetch_sub(length, Ordering::Relaxed);
                continue;
            }
            let packet = buffer[..length].to_vec();
            let _ = sender.try_send(QueuedDatagram {
                data: packet,
                queued: queued.clone(),
            });
        }

        sessions.lock().unwrap_or_else(|e| e.into_inner()).clear();
        drop(sessions);
        session_tasks.abort_all();
        while let Some(joined) = session_tasks.join_next().await {
            if let Err(error) = joined {
                tracing::debug!(%error, "local UDP session task ended abnormally");
            }
        }
    })
}

async fn run_session(task: SessionTask, mut queue: mpsc::Receiver<QueuedDatagram>) {
    let SessionTask {
        socket,
        remote,
        service,
        session,
        sessions,
        _permit,
        id,
    } = task;
    let cancel = session.cancel_token();
    let result: crate::Result<()> = async {
        let deadline = Instant::now() + RETRY_DEADLINE;
        let mut data = loop {
            match tokio::time::timeout_at(deadline, session.open_data_stream(&service, "udp")).await {
                Ok(Ok(data)) => break data,
                Err(_) => return Ok(()),
                Ok(Err(_)) if cancel.is_cancelled() => return Ok(()),
                Ok(Err(error)) => {
                    tracing::debug!(%remote, %error, "UDP data stream failed; retrying");
                    if Instant::now() >= deadline {
                        return Ok(());
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(RETRY_DELAY) => {}
                    }
                }
            }
        };
        let mut last_activity = Instant::now();
        let mut buffer = vec![0u8; MAX_DATAGRAM];

        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = sleep_until(last_activity + SESSION_IDLE) => return Ok(()),
                packet = queue.recv() => {
                    let Some(packet) = packet else { return Ok(()) };
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        result = tokio::time::timeout(SESSION_IDLE, async {
                            data.write_all(&packet.data).await?;
                            data.flush().await
                        }) => {
                            match result {
                                Ok(result) => result?,
                                Err(_) => return Ok(()),
                            }
                        }
                    }
                    last_activity = Instant::now();
                }
                read = data.read(&mut buffer) => {
                    let read = read?;
                    if read == 0 {
                        return Ok(());
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        result = tokio::time::timeout(SESSION_IDLE, socket.send_to(&buffer[..read], remote)) => {
                            match result {
                                Ok(result) => { result?; }
                                Err(_) => return Ok(()),
                            }
                        }
                    }
                    last_activity = Instant::now();
                }
            }
        }
    }
    .await;

    if let Err(error) = result {
        tracing::debug!(%remote, %error, "UDP session ended");
    }
    let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
    if map.get(&remote).map(|entry| entry.id) == Some(id) {
        map.remove(&remote);
    }
}
