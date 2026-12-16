//! Server role: control sessions, service validation, TCP/UDP forwarding and
//! direct QUIC after a successful punch.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use f2p_config::Config;
use f2p_proto::signal::{
    NatEndpoint, NatType, PunchMethod, PunchReady, ServerReply, determine_punch_method,
};
use f2p_proto::{
    MessageType, control_protocol, data_protocol, data_zstd_protocol, nat_protocol,
    read_message_limited, signaling_protocol, write_message,
};
use f2p_punch::{
    DirectEndpoint, MAX_PUNCH_DATAGRAMS, NatInfo, PUNCH_TIMEOUT, QuicConnection,
    RELAYED_PUNCH_DATAGRAMS, STREAM_CONTROL, STREAM_DATA, STREAM_DATA_ZSTD, SocketArray, TOKEN_LEN,
    accept_stream, punch_both_easy_with_budget, punch_cone_to_cone, punch_cone_to_sym_with_budget,
    punch_sym_to_cone_with_budget, rendezvous_port, session_token,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::{compat::FuturesAsyncReadCompatExt, sync::CancellationToken};

use crate::{
    auth,
    control::{BoxedStream, ControlStream},
    data::DataStream,
    error::{Error, sanitized},
    heartbeat, holepunch,
    proxy::{TCP_BUFFER_SIZE, UDP_BUFFER_SIZE, copy_bidirectional_idle},
    services::{ServiceDecision, ServiceRegistry, service_response},
};

const SESSION_TAG: &str = "authenticated-client";
const DATA_IDLE: Duration = Duration::from_secs(60);
const NAT_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const NAT_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const NAT_QUERY_WAIT: Duration = Duration::from_secs(3);
const DATA_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const TARGET_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CHANNEL_DEPTH: usize = 16;
const RELAYED_PUNCH_WINDOW: Duration = Duration::from_secs(60);
const RELAYED_PUNCH_REQUESTS: u8 = 3;
const DIRECT_PUNCH_REQUESTS: u8 = 6;
const AUTH_FAILURE_BASE: Duration = Duration::from_millis(500);
const AUTH_FAILURE_MAX: Duration = Duration::from_secs(8);
const AUTH_FAILURE_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_FAILURE_ENTRIES: usize = 4096;

/// Keep the last usable mapping while a single background probe refreshes it.
#[derive(Default)]
struct NatCache {
    mapping: Mutex<Option<(NatInfo, tokio::time::Instant)>>,
    refresh: Notify,
    known: Notify,
}

impl NatCache {
    fn update(&self, info: NatInfo, now: tokio::time::Instant) {
        *self.mapping.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((info, now + NAT_REFRESH_INTERVAL));
        self.known.notify_waiters();
    }

    fn get(&self, now: tokio::time::Instant) -> Option<NatInfo> {
        let mut mapping = self.mapping.lock().unwrap_or_else(|e| e.into_inner());
        let (info, due) = mapping.as_mut()?;
        if now >= *due {
            *due = now + NAT_REFRESH_INTERVAL;
            self.refresh.notify_one();
        }
        Some(*info)
    }

    /// Wait up to `wait` for the first NAT detection; returns immediately once
    /// a cached value exists.
    async fn wait_known(&self, wait: Duration) -> Option<NatInfo> {
        if let Some(info) = self.get(tokio::time::Instant::now()) {
            return Some(info);
        }
        let notified = self.known.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(info) = self.get(tokio::time::Instant::now()) {
            return Some(info);
        }
        let _ = tokio::time::timeout(wait, &mut notified).await;
        self.get(tokio::time::Instant::now())
    }
}

struct SessionSlot {
    id: u64,
    cancel: CancellationToken,
}

struct DirectSessionSlot {
    id: u64,
    cancel: CancellationToken,
}

struct DirectSessionGuard {
    id: u64,
    sessions: Arc<Mutex<Vec<DirectSessionSlot>>>,
}

impl DirectSessionGuard {
    fn register(
        sessions: Arc<Mutex<Vec<DirectSessionSlot>>>,
        id: u64,
        cancel: CancellationToken,
    ) -> Self {
        sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(DirectSessionSlot { id, cancel });
        Self { id, sessions }
    }
}

impl Drop for DirectSessionGuard {
    fn drop(&mut self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|slot| slot.id != self.id);
    }
}

struct SessionEntryGuard {
    peer: f2p_net::PeerId,
    id: u64,
    sessions: Arc<Mutex<HashMap<f2p_net::PeerId, SessionSlot>>>,
    active: bool,
}

/// State shared by the control and data streams of one direct QUIC
/// connection. Authorization is scoped to the connection that passed the
/// password handshake, not to a peer id that a relay could have asserted.
struct DirectSession {
    authenticated: Arc<AtomicUsize>,
    close: CancellationToken,
}

struct DirectAuthGuard(Arc<AtomicUsize>);

impl DirectAuthGuard {
    fn new(direct: &DirectSession) -> Self {
        direct.authenticated.fetch_add(1, Ordering::AcqRel);
        Self(direct.authenticated.clone())
    }
}

impl Drop for DirectAuthGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct DirectCloseGuard(CancellationToken);

impl Drop for DirectCloseGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl SessionEntryGuard {
    fn remove(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&self.peer).map(|slot| slot.id) == Some(self.id) {
            map.remove(&self.peer);
            true
        } else {
            false
        }
    }
}

impl Drop for SessionEntryGuard {
    fn drop(&mut self) {
        self.remove();
    }
}

struct PunchRateWindow {
    start: tokio::time::Instant,
    requests: u8,
}

struct AuthFailure {
    count: u32,
    last: tokio::time::Instant,
}

struct PunchGuard {
    peer: f2p_net::PeerId,
    active: Arc<Mutex<HashSet<f2p_net::PeerId>>>,
    _permit: OwnedSemaphorePermit,
}

struct PeerGuard {
    peer: f2p_net::PeerId,
    active: Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for PeerGuard {
    fn drop(&mut self) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = active.get_mut(&self.peer) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.peer);
            }
        }
    }
}

impl Drop for PunchGuard {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.peer);
    }
}

/// Options for a server host. By default, hosts use the public DHT.
#[derive(Clone, Default)]
pub struct ServerOptions {
    pub host: f2p_net::HostOptions,
    /// Optional static relay reservation. The client then connects to the
    /// server's `/p2p-circuit` address instead of using DHT discovery.
    pub relay: Option<f2p_net::Multiaddr>,
}

struct ServerContext {
    node: f2p_net::Node,
    config: Arc<Config>,
    registry: Arc<ServiceRegistry>,
    sessions: Arc<Mutex<HashMap<f2p_net::PeerId, SessionSlot>>>,
    direct_sessions: Arc<Mutex<Vec<DirectSessionSlot>>>,
    next_session_id: Arc<AtomicU64>,
    cancel: CancellationToken,
    nat: NatCache,
    stun_servers: Vec<String>,
    allow_private_punch: bool,
    auth_cpu: Arc<Semaphore>,
    auth_failures: Arc<Mutex<HashMap<f2p_net::PeerId, AuthFailure>>>,
    service_failures: Arc<Mutex<HashMap<(f2p_net::PeerId, String), AuthFailure>>>,
    pre_auth_slots: Arc<Semaphore>,
    pre_auth_peers: Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
    data_slots: Arc<Semaphore>,
    data_peers: Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
    signaling_slots: Arc<Semaphore>,
    signaling_peers: Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
    nat_slots: Arc<Semaphore>,
    nat_peers: Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
    punch_slots: Arc<Semaphore>,
    active_punches: Arc<Mutex<HashSet<f2p_net::PeerId>>>,
    relayed_punches: Arc<Mutex<HashMap<f2p_net::PeerId, PunchRateWindow>>>,
    hard_scans: crate::scan_limit::ScanLimiter,
    direct_slots: Arc<Semaphore>,
    direct_peers: Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
}

impl ServerContext {
    fn nat(&self) -> Option<NatInfo> {
        self.nat.get(tokio::time::Instant::now())
    }

    async fn watch_nat(&self) {
        let mut announced = false;
        loop {
            if !announced {
                tracing::info!("Detecting server NAT type...");
                announced = true;
            }
            match f2p_punch::nat::detect(&self.stun_servers, holepunch::STUN_TIMEOUT).await {
                Ok(info) => {
                    tracing::info!(
                        nat = ?info.nat_type,
                        public = %format!("{}:{}", info.public_ip, info.public_port),
                        "Server NAT detected"
                    );
                    self.nat.update(info, tokio::time::Instant::now());
                    self.nat.refresh.notified().await;
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        retry = ?NAT_RETRY_INTERVAL,
                        "Server NAT detection failed"
                    );
                    tokio::time::sleep(NAT_RETRY_INTERVAL).await;
                }
            }
        }
    }

    fn begin_peer(
        slots: &Arc<Semaphore>,
        peers: &Arc<Mutex<HashMap<f2p_net::PeerId, usize>>>,
        peer: f2p_net::PeerId,
        per_peer: usize,
        limit_message: &'static str,
    ) -> crate::Result<PeerGuard> {
        let permit = slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Protocol(limit_message.into()))?;
        let mut active = peers.lock().unwrap_or_else(|e| e.into_inner());
        let count = active.entry(peer).or_default();
        if *count >= per_peer {
            return Err(Error::Protocol(limit_message.into()));
        }
        *count += 1;
        drop(active);
        Ok(PeerGuard {
            peer,
            active: peers.clone(),
            _permit: permit,
        })
    }

    fn begin_pre_auth(&self, peer: f2p_net::PeerId) -> crate::Result<PeerGuard> {
        Self::begin_peer(
            &self.pre_auth_slots,
            &self.pre_auth_peers,
            peer,
            2,
            "too many pending authentications",
        )
    }

    fn record_failure<K: Eq + std::hash::Hash>(
        failures: &Mutex<HashMap<K, AuthFailure>>,
        key: K,
    ) -> Duration {
        let now = tokio::time::Instant::now();
        let mut failures = failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.retain(|_, failure| now.duration_since(failure.last) < AUTH_FAILURE_TTL);
        if failures.len() >= MAX_FAILURE_ENTRIES && !failures.contains_key(&key) {
            return AUTH_FAILURE_MAX;
        }
        let failure = failures.entry(key).or_insert(AuthFailure {
            count: 0,
            last: now,
        });
        failure.count = failure.count.saturating_add(1);
        failure.last = now;
        AUTH_FAILURE_BASE
            .saturating_mul(1 << failure.count.min(4))
            .min(AUTH_FAILURE_MAX)
    }

    fn record_auth_failure(&self, peer: f2p_net::PeerId) -> Duration {
        Self::record_failure(&self.auth_failures, peer)
    }

    fn record_service_failure(&self, peer: f2p_net::PeerId, service: &str) -> Duration {
        Self::record_failure(&self.service_failures, (peer, service.to_string()))
    }

    fn clear_service_failures(&self, peer: f2p_net::PeerId, service: &str) {
        self.service_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(peer, service.to_string()));
    }

    fn clear_auth_failures(&self, peer: f2p_net::PeerId) {
        self.auth_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&peer);
    }

    fn begin_data(&self, peer: f2p_net::PeerId) -> crate::Result<PeerGuard> {
        Self::begin_peer(
            &self.data_slots,
            &self.data_peers,
            peer,
            32,
            "too many inbound data streams",
        )
    }

    fn begin_signaling(&self, peer: f2p_net::PeerId) -> crate::Result<PeerGuard> {
        Self::begin_peer(
            &self.signaling_slots,
            &self.signaling_peers,
            peer,
            4,
            "too many pending hole-punch requests",
        )
    }

    fn begin_nat_query(&self, peer: f2p_net::PeerId) -> crate::Result<PeerGuard> {
        Self::begin_peer(
            &self.nat_slots,
            &self.nat_peers,
            peer,
            4,
            "too many pending NAT queries",
        )
    }

    /// Relayed requests are not bound to a source address, so the claimed
    /// target is only as trustworthy as the peer. A small per-peer window
    /// covers client retries while making repeated sweeps costly; direct
    /// requests are rate-limited too, so unauthenticated peers cannot hold
    /// every punch slot indefinitely.
    fn begin_punch_request(&self, peer: f2p_net::PeerId, relayed: bool) -> bool {
        let limit = if relayed {
            RELAYED_PUNCH_REQUESTS
        } else {
            DIRECT_PUNCH_REQUESTS
        };
        let now = tokio::time::Instant::now();
        let mut windows = self
            .relayed_punches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        windows.retain(|_, window| now.duration_since(window.start) < RELAYED_PUNCH_WINDOW);
        let window = windows.entry(peer).or_insert(PunchRateWindow {
            start: now,
            requests: 0,
        });
        if window.requests >= limit {
            return false;
        }
        window.requests += 1;
        true
    }

    fn begin_direct(&self, peer: f2p_net::PeerId) -> crate::Result<PeerGuard> {
        Self::begin_peer(
            &self.direct_slots,
            &self.direct_peers,
            peer,
            1,
            "a direct connection for this peer already exists",
        )
    }
}

/// A running server. Call [`Server::run`] to accept sessions.
pub struct Server {
    context: Arc<ServerContext>,
    control_rx: mpsc::Receiver<f2p_net::InboundStream>,
    data_rx: mpsc::Receiver<f2p_net::InboundStream>,
    data_zstd_rx: mpsc::Receiver<f2p_net::InboundStream>,
    signaling_rx: mpsc::Receiver<f2p_net::InboundStream>,
    nat_rx: mpsc::Receiver<f2p_net::InboundStream>,
    acceptors: Vec<JoinHandle<()>>,
    handlers: JoinSet<()>,
}

impl Server {
    pub async fn start(config: Config) -> crate::Result<Self> {
        Self::start_with(config, ServerOptions::default()).await
    }

    pub async fn start_with(config: Config, options: ServerOptions) -> crate::Result<Self> {
        Self::start_prepared(crate::PreparedConfig::new(config)?, options).await
    }

    pub async fn start_prepared(
        prepared: crate::PreparedConfig,
        options: ServerOptions,
    ) -> crate::Result<Self> {
        let config = prepared.0;
        let (node, listen_addrs) =
            f2p_net::build_with_deferred_listen(&config, &options.host).await?;
        let registry = Arc::new(ServiceRegistry::from_server(&config.server));
        let stun_servers = holepunch::stun_servers(&config);
        let allow_private_punch = config.common.allow_private_punch_targets;

        // Install every protocol handler before any listener becomes reachable
        // so a client cannot connect and open a stream during startup.
        let control = node.set_stream_handler(&control_protocol()).await?;
        let data = node.set_stream_handler(&data_protocol()).await?;
        let data_zstd = node.set_stream_handler(&data_zstd_protocol()).await?;
        let signaling = node.set_stream_handler(&signaling_protocol()).await?;
        let nat = node.set_stream_handler(&nat_protocol()).await?;

        let (control_tx, control_rx) = mpsc::channel(CHANNEL_DEPTH);
        let (data_tx, data_rx) = mpsc::channel(CHANNEL_DEPTH);
        let (zstd_tx, data_zstd_rx) = mpsc::channel(CHANNEL_DEPTH);
        let (signaling_tx, signaling_rx) = mpsc::channel(CHANNEL_DEPTH);
        let (nat_tx, nat_rx) = mpsc::channel(CHANNEL_DEPTH);
        let acceptors = vec![
            spawn_acceptor(control, control_tx, "control"),
            spawn_acceptor(data, data_tx, "data"),
            spawn_acceptor(data_zstd, zstd_tx, "data+zstd"),
            spawn_acceptor(signaling, signaling_tx, "holepunch"),
            spawn_acceptor(nat, nat_tx, "nat"),
        ];

        if let Some(relay) = &options.relay {
            node.listen_on_relay(relay).await?;
        }
        for addr in &listen_addrs {
            if let Err(error) = node.listen_on(addr).await {
                tracing::warn!(%addr, %error, "listen address failed");
            }
        }

        let context = Arc::new(ServerContext {
            node,
            config: Arc::new(config),
            registry,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            direct_sessions: Arc::new(Mutex::new(Vec::new())),
            next_session_id: Arc::new(AtomicU64::new(1)),
            cancel: CancellationToken::new(),
            nat: NatCache::default(),
            stun_servers,
            allow_private_punch,
            auth_cpu: Arc::new(Semaphore::new(2)),
            auth_failures: Arc::new(Mutex::new(HashMap::new())),
            service_failures: Arc::new(Mutex::new(HashMap::new())),
            pre_auth_slots: Arc::new(Semaphore::new(64)),
            pre_auth_peers: Arc::new(Mutex::new(HashMap::new())),
            data_slots: Arc::new(Semaphore::new(64)),
            data_peers: Arc::new(Mutex::new(HashMap::new())),
            signaling_slots: Arc::new(Semaphore::new(16)),
            signaling_peers: Arc::new(Mutex::new(HashMap::new())),
            nat_slots: Arc::new(Semaphore::new(16)),
            nat_peers: Arc::new(Mutex::new(HashMap::new())),
            punch_slots: Arc::new(Semaphore::new(8)),
            active_punches: Arc::new(Mutex::new(HashSet::new())),
            relayed_punches: Arc::new(Mutex::new(HashMap::new())),
            hard_scans: crate::scan_limit::ScanLimiter::new(),
            direct_slots: Arc::new(Semaphore::new(64)),
            direct_peers: Arc::new(Mutex::new(HashMap::new())),
        });
        let handlers = JoinSet::new();

        Ok(Self {
            context,
            control_rx,
            data_rx,
            data_zstd_rx,
            signaling_rx,
            nat_rx,
            acceptors,
            handlers,
        })
    }

    pub fn node(&self) -> &f2p_net::Node {
        &self.context.node
    }

    pub fn cancel(&self) {
        self.context.cancel.cancel();
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.context.cancel.clone()
    }

    /// Runs until [`Server::cancel`] is called.
    pub async fn run(mut self) -> crate::Result<()> {
        if !self.context.stun_servers.is_empty() {
            let context = self.context.clone();
            self.handlers.spawn(async move {
                tokio::select! {
                    _ = context.cancel.cancelled() => {},
                    _ = context.watch_nat() => {},
                }
            });
        }
        loop {
            tokio::select! {
                _ = self.context.cancel.cancelled() => break,
                Some(inbound) = self.control_rx.recv() => {
                    if inbound.relayed {
                        let client = f2p_net::short_peer_id(&inbound.peer);
                        tracing::debug!(
                            client = %client,
                            "rejecting a relayed control stream"
                        );
                        continue;
                    }
                    let client = f2p_net::short_peer_id(&inbound.peer);
                    let addr = f2p_net::short_multiaddr(&inbound.observed_addr);
                    tracing::info!(client = %client, addr = %addr, "New control stream");
                    let context = self.context.clone();
                    self.handlers.spawn(async move {
                        let peer = inbound.peer;
                        let stream = Box::new(inbound.stream.compat());
                        if let Err(error) = run_control_session(peer, stream, context, None).await {
                            tracing::debug!(client = %client, %error, "control session ended");
                        }
                    });
                }
                Some(inbound) = self.data_rx.recv() => {
                    self.spawn_inbound_data(inbound, false);
                }
                Some(inbound) = self.data_zstd_rx.recv() => {
                    self.spawn_inbound_data(inbound, true);
                }
                Some(inbound) = self.signaling_rx.recv() => {
                    let guard = match self.context.begin_signaling(inbound.peer) {
                        Ok(guard) => guard,
                        Err(error) => {
                            let client = f2p_net::short_peer_id(&inbound.peer);
                            tracing::debug!(client = %client, %error, "rejecting a hole-punch request");
                            continue;
                        }
                    };
                    let context = self.context.clone();
                    self.handlers.spawn(async move {
                        let peer = inbound.peer;
                        let relayed = inbound.relayed;
                        let observed = inbound.observed_addr.clone();
                        let stream = Box::new(inbound.stream.compat());
                        if let Err(error) = handle_signaling(peer, relayed, observed, stream, context, guard).await {
                            let client = f2p_net::short_peer_id(&peer);
                            match &error {
                                Error::Protocol(_) => {
                                    tracing::debug!(client = %client, %error, "Signaling rejected");
                                }
                                _ => {
                                    tracing::error!(client = %client, %error, "Signaling failed");
                                }
                            }
                        }
                    });
                }
                Some(inbound) = self.nat_rx.recv() => {
                    let guard = match self.context.begin_nat_query(inbound.peer) {
                        Ok(guard) => guard,
                        Err(error) => {
                            let client = f2p_net::short_peer_id(&inbound.peer);
                            tracing::debug!(client = %client, %error, "rejecting a NAT query");
                            continue;
                        }
                    };
                    let context = self.context.clone();
                    self.handlers.spawn(async move {
                        let _guard = guard;
                        let client = f2p_net::short_peer_id(&inbound.peer);
                        let nat = context
                            .nat
                            .wait_known(NAT_QUERY_WAIT)
                            .await
                            .map_or(NatType::Unknown, |info| info.nat_type);
                        tracing::debug!(client = %client, nat = ?nat, "NAT query");
                        let mut stream = Box::new(inbound.stream.compat());
                        if let Err(error) = holepunch::server_send_nat(&mut stream, nat).await {
                            tracing::debug!(client = %client, %error, "NAT query reply failed");
                        }
                    });
                }
                Some(joined) = self.handlers.join_next(), if !self.handlers.is_empty() => {
                    if let Err(error) = joined {
                        tracing::debug!(%error, "session task ended abnormally");
                    }
                }
            }
        }

        let clients = self
            .context
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
            + self
                .context
                .direct_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
        if clients == 0 {
            tracing::info!("No connected clients to notify");
        } else {
            tracing::info!(clients, "Notifying connected clients of server shutdown");
        }

        for slot in self
            .context
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            slot.cancel.cancel();
        }
        for slot in self
            .context
            .direct_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            slot.cancel.cancel();
        }
        // Give control sessions a moment to send their shutdown notice and
        // finish their cleanup before aborting long-lived stream tasks.
        let drained = tokio::time::timeout(Duration::from_secs(2), async {
            while self.handlers.join_next().await.is_some() {}
        })
        .await
        .is_ok();
        self.handlers.abort_all();
        if !drained {
            tracing::warn!(
                "Shutdown notification drain timed out; aborted remaining session tasks"
            );
        } else if clients > 0 {
            tracing::info!("All shutdown notifications sent");
        }
        Ok(())
    }

    fn spawn_inbound_data(&mut self, inbound: f2p_net::InboundStream, zstd: bool) {
        let client = f2p_net::short_peer_id(&inbound.peer);
        if inbound.relayed {
            tracing::debug!(client = %client, "rejecting a relayed data stream");
            return;
        }
        let peer = inbound.peer;
        let session_cancel = self
            .context
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer)
            .map(|slot| slot.cancel.clone());
        let Some(session_cancel) = session_cancel else {
            tracing::warn!(
                client = %client,
                "Rejecting a data stream from an unauthenticated peer"
            );
            return;
        };
        let guard = match self.context.begin_data(peer) {
            Ok(guard) => guard,
            Err(error) => {
                tracing::debug!(client = %client, %error, "rejecting an inbound data stream");
                return;
            }
        };
        let context = self.context.clone();
        self.handlers.spawn(async move {
            let _guard = guard;
            let stream = Box::new(inbound.stream.compat());
            if let Err(error) =
                handle_data_stream(peer, stream, zstd, context, session_cancel).await
            {
                tracing::debug!(client = %client, %error, "data stream ended");
            }
        });
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.context.cancel.cancel();
        for acceptor in &self.acceptors {
            acceptor.abort();
        }
    }
}

async fn run_control_session(
    peer: f2p_net::PeerId,
    stream: BoxedStream,
    context: Arc<ServerContext>,
    direct: Option<DirectSession>,
) -> crate::Result<()> {
    let mut stream = stream;
    let client = f2p_net::short_peer_id(&peer);
    let _direct_close = direct
        .as_ref()
        .map(|direct| DirectCloseGuard(direct.close.clone()));
    let pre_auth = context.begin_pre_auth(peer)?;
    if !context.config.server.password_hash.is_empty() {
        tracing::info!(
            client = %client,
            timeout = ?auth::AUTH_TIMEOUT,
            "Waiting for client authentication"
        );
    }
    let auth_result = {
        let authenticate = auth::server_authenticate_stream(
            &mut stream,
            &context.config.server.password_hash,
            &context.auth_cpu,
        );
        tokio::select! {
            _ = context.cancel.cancelled() => return Ok(()),
            result = authenticate => result,
        }
    };
    match auth_result {
        Ok(()) => {
            context.clear_auth_failures(peer);
            drop(pre_auth);
            tracing::info!(client = %client, "Client authentication successful");
        }
        Err(error) => {
            // Keep the admission slot while backing off so a failed attempt
            // cannot immediately retry, and grow the delay per peer.
            let delay = context.record_auth_failure(peer);
            tracing::warn!(client = %client, %error, "Authentication failed");
            tokio::select! {
                _ = context.cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(delay) => {}
            }
            drop(pre_auth);
            return Err(error);
        }
    }
    let mut control = ControlStream::from_boxed(stream);
    let _auth = direct.as_ref().map(DirectAuthGuard::new);

    let session_cancel = CancellationToken::new();
    let mut session = None;
    if direct.is_none() {
        let session_id = context.next_session_id.fetch_add(1, Ordering::Relaxed);
        let previous = context
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                peer,
                SessionSlot {
                    id: session_id,
                    cancel: session_cancel.clone(),
                },
            );
        if let Some(previous) = previous {
            previous.cancel.cancel();
        }
        session = Some(SessionEntryGuard {
            peer,
            id: session_id,
            sessions: context.sessions.clone(),
            active: true,
        });
        if let Err(error) = context.node.tag_peer(peer, SESSION_TAG, 100).await {
            tracing::warn!(client = %client, %error, "could not tag the authenticated peer");
        }
    }
    let _direct_session_guard = direct.as_ref().map(|_| {
        let id = context.next_session_id.fetch_add(1, Ordering::Relaxed);
        DirectSessionGuard::register(context.direct_sessions.clone(), id, session_cancel.clone())
    });
    if context.cancel.is_cancelled() {
        session_cancel.cancel();
    }

    let result =
        heartbeat::run_server(&mut control, &context.registry, &session_cancel, &client).await;
    // The control session owns all data streams opened under it; ending it
    // must cancel them even if the later disconnect does not take effect.
    session_cancel.cancel();
    if let Err(error) = &result {
        tracing::warn!(client = %client, %error, "Control session ended");
    }

    if let Some(mut session) = session
        && session.remove()
    {
        let _ = context.node.untag_peer(peer, SESSION_TAG).await;
        let still_absent = context
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer)
            .is_none();
        if still_absent {
            let _ = context.node.disconnect(peer).await;
        }
    }
    tracing::info!(client = %client, "Client disconnected");
    result
}

async fn handle_data_stream(
    peer: f2p_net::PeerId,
    stream: BoxedStream,
    zstd: bool,
    context: Arc<ServerContext>,
    session_cancel: CancellationToken,
) -> crate::Result<()> {
    // Cancellation also covers the service handshake and target connection.
    tokio::select! {
        biased;
        _ = context.cancel.cancelled() => Ok(()),
        _ = session_cancel.cancelled() => Ok(()),
        result = forward_data(peer, stream, zstd, &context) => result,
    }
}

async fn forward_stream<S>(
    data: DataStream,
    local: S,
    client: &str,
    service: &str,
    protocol: &str,
    target: &str,
    buffer_size: usize,
) -> crate::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tracing::info!(
        client = %client,
        service = %service,
        protocol = %protocol,
        target = %target,
        "Connected to target"
    );
    match copy_bidirectional_idle(data, local, DATA_IDLE, buffer_size).await {
        Ok(()) => {
            tracing::debug!(
                client = %client,
                service = %service,
                protocol = %protocol,
                target = %target,
                "Forwarding ended"
            );
            Ok(())
        }
        Err(error) => {
            tracing::debug!(
                client = %client,
                service = %service,
                protocol = %protocol,
                target = %target,
                %error,
                "Forwarding ended"
            );
            Err(error.into())
        }
    }
}

async fn forward_data(
    peer: f2p_net::PeerId,
    stream: BoxedStream,
    zstd: bool,
    context: &ServerContext,
) -> crate::Result<()> {
    let client = f2p_net::short_peer_id(&peer);
    let params = crate::data::params_from_config(&context.config);
    let mut data = DataStream::with_compression(stream, zstd, params);
    data.set_compression_info("server", "", &client, "");

    let request = tokio::time::timeout(
        DATA_HANDSHAKE_TIMEOUT,
        read_message_limited(&mut data, crate::data::DATA_MESSAGE_LIMIT),
    )
    .await
    .map_err(|_| Error::Timeout("data stream service request"))??;
    if request.message_type() != Some(MessageType::ServiceRequest) {
        return Err(Error::Protocol(format!(
            "expected a service request, got {:?}",
            request.message_type()
        )));
    }

    let service = sanitized(&request.service_name);
    let protocol_label = sanitized(&request.protocol);
    data.set_compression_info("", &service, "", &protocol_label);
    let mut decision = context.registry.validate(&request);
    if let ServiceDecision::Ready { compress, .. } = &decision
        && *compress != zstd
    {
        decision = ServiceDecision::Rejected {
            code: f2p_proto::ErrorCode::ProtocolNotSupported,
            message: "stream compression does not match the service".into(),
        };
    }
    if let ServiceDecision::Rejected { code, message } = &decision {
        tracing::debug!(
            client = %client,
            service = %service,
            protocol = %protocol_label,
            code = ?code,
            reason = %sanitized(message),
            "Service request rejected"
        );
    }
    match &decision {
        ServiceDecision::Rejected {
            code: f2p_proto::ErrorCode::InvalidPassword,
            ..
        } => {
            let delay = context.record_service_failure(peer, &request.service_name);
            tokio::time::sleep(delay).await;
        }
        ServiceDecision::Ready { .. } => {
            context.clear_service_failures(peer, &request.service_name)
        }
        ServiceDecision::Rejected { .. } => {}
    }
    tokio::time::timeout(DATA_HANDSHAKE_TIMEOUT, async {
        write_message(&mut data, &service_response(&request, &decision)).await?;
        data.flush().await?;
        Ok::<(), Error>(())
    })
    .await
    .map_err(|_| Error::Timeout("data stream service response"))??;

    let ServiceDecision::Ready { target, .. } = decision else {
        return Ok(());
    };
    let target_label = sanitized(&target);
    tracing::info!(
        client = %client,
        service = %service,
        protocol = %protocol_label,
        target = %target_label,
        compress = zstd,
        "Forwarding request"
    );
    let data = if request.protocol == "udp" {
        data.into_datagram()
    } else {
        data
    };

    match request.protocol.as_str() {
        "tcp" => {
            let local = match tokio::time::timeout(
                TARGET_CONNECT_TIMEOUT,
                tokio::net::TcpStream::connect(&target),
            )
            .await
            {
                Ok(Ok(local)) => local,
                Ok(Err(error)) => {
                    tracing::warn!(
                        client = %client,
                        service = %service,
                        protocol = %protocol_label,
                        target = %target_label,
                        %error,
                        "Could not connect to target"
                    );
                    return Err(error.into());
                }
                Err(_) => {
                    tracing::warn!(
                        client = %client,
                        service = %service,
                        protocol = %protocol_label,
                        target = %target_label,
                        "Timed out connecting to target"
                    );
                    return Err(Error::Timeout("target TCP connect"));
                }
            };
            forward_stream(
                data,
                local,
                &client,
                &service,
                &protocol_label,
                &target_label,
                TCP_BUFFER_SIZE,
            )
            .await?;
        }
        "udp" => {
            let local = match tokio::time::timeout(
                TARGET_CONNECT_TIMEOUT,
                crate::udp::UdpConn::connect(&target),
            )
            .await
            {
                Ok(Ok(local)) => local,
                Ok(Err(error)) => {
                    tracing::warn!(
                        client = %client,
                        service = %service,
                        protocol = %protocol_label,
                        target = %target_label,
                        %error,
                        "Could not connect to target"
                    );
                    return Err(error.into());
                }
                Err(_) => {
                    tracing::warn!(
                        client = %client,
                        service = %service,
                        protocol = %protocol_label,
                        target = %target_label,
                        "Timed out connecting to target"
                    );
                    return Err(Error::Timeout("target UDP connect"));
                }
            };
            forward_stream(
                data,
                local,
                &client,
                &service,
                &protocol_label,
                &target_label,
                UDP_BUFFER_SIZE,
            )
            .await?;
        }
        _ => {
            return Err(Error::Protocol(format!(
                "protocol '{}' is not implemented for data streams",
                sanitized(&request.protocol)
            )));
        }
    }
    Ok(())
}

async fn handle_signaling(
    peer: f2p_net::PeerId,
    relayed: bool,
    observed: f2p_net::Multiaddr,
    mut stream: BoxedStream,
    context: Arc<ServerContext>,
    signaling_guard: PeerGuard,
) -> crate::Result<()> {
    let client_label = f2p_net::short_peer_id(&peer);
    tracing::info!(
        client = %client_label,
        relayed,
        "Hole punch signaling request"
    );
    let mut client = holepunch::read_client_info(&mut stream).await?;
    tracing::info!(
        client = %client_label,
        nat = ?client.endpoint.nat_type,
        public = %format!("{}:{}", client.endpoint.public_ip, client.endpoint.public_port),
        window = ?client.window,
        tid = client.tid,
        "Received client NAT info"
    );
    if !valid_signaled_endpoint(client.endpoint, client.window) {
        tracing::debug!(client = %client_label, "Signaled punch port is zero");
        send_error_reply(&mut stream, context.nat(), PunchMethod::None).await?;
        return Err(Error::Protocol("signaled punch port is zero".into()));
    }
    if !relayed && let Some(observed) = observed_ip(&observed) {
        match observed {
            IpAddr::V4(observed) => {
                // Multi-exit NATs can expose a different STUN address than
                // the one used towards this server. The observed IP is the
                // only safe target; keep the signaled port.
                client.endpoint.public_ip = observed;
            }
            IpAddr::V6(_) => {
                send_error_reply(&mut stream, context.nat(), PunchMethod::None).await?;
                return Err(Error::Protocol(
                    "signaled punch address does not match the connection source".into(),
                ));
            }
        }
    }
    let Some(server_nat) = context.nat() else {
        tracing::warn!(
            client = %client_label,
            "NAT not yet detected, rejecting signaling request"
        );
        send_error_reply(&mut stream, context.nat(), PunchMethod::None).await?;
        return Err(Error::Protocol("NAT detection is not ready".into()));
    };

    let mut method = determine_punch_method(client.endpoint.nat_type, server_nat.nat_type);
    tracing::debug!(
        client = %client_label,
        ?method,
        client_nat = ?client.endpoint.nat_type,
        server_nat = ?server_nat.nat_type,
        "Hole-punch method selected"
    );
    if method == PunchMethod::None {
        send_error_reply(&mut stream, Some(server_nat), method).await?;
        return Err(Error::Protocol("no viable punch method".into()));
    }
    if !is_punchable_target(
        client.endpoint.public_ip,
        observed_ip(&observed),
        context.allow_private_punch,
    ) {
        tracing::debug!(
            client = %client_label,
            "Refusing an unsafe punch target"
        );
        send_error_reply(&mut stream, Some(server_nat), method).await?;
        return Err(Error::Protocol("refusing an unsafe punch target".into()));
    }
    let hard_scan = method == PunchMethod::SymToCone
        && server_nat.nat_type.is_cone()
        && client.window.is_none();
    let permit = match context.punch_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            tracing::debug!(
                client = %client_label,
                "Too many hole punches in progress"
            );
            send_error_reply(&mut stream, Some(server_nat), method).await?;
            return Err(Error::Protocol("too many punches in progress".into()));
        }
    };
    let inserted = context
        .active_punches
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(peer);
    if !inserted {
        send_error_reply(&mut stream, Some(server_nat), method).await?;
        return Err(Error::Protocol(
            "a punch for this peer is already running".into(),
        ));
    }
    let guard = PunchGuard {
        peer,
        active: context.active_punches.clone(),
        _permit: permit,
    };
    if !context.begin_punch_request(peer, relayed) {
        tracing::debug!(
            client = %client_label,
            "Too many hole-punch requests"
        );
        send_error_reply(&mut stream, Some(server_nat), method).await?;
        return Err(Error::Protocol("too many hole-punch requests".into()));
    }
    if hard_scan && !context.hard_scans.allow(client.endpoint.public_ip) {
        tracing::debug!(
            client = %client_label,
            target = %client.endpoint.public_ip,
            "Hard-symmetric probe rate limit reached"
        );
        send_error_reply(&mut stream, Some(server_nat), method).await?;
        return Err(Error::Protocol(
            "too many hard-symmetric punch requests for target".into(),
        ));
    }

    let token = session_token();
    let mut punch_socket = None;
    let mut array = None;
    let mut my_nat = server_nat;
    let mut window = f2p_proto::signal::PortWindow::NONE;

    match server_nat.nat_type {
        NatType::Cone | NatType::Open => {
            match holepunch::create_socket(&context.stun_servers).await {
                Ok((socket, mapped)) => {
                    my_nat = holepunch::nat_info(server_nat.nat_type, mapped);
                    tracing::info!(
                        client = %client_label,
                        public = %format!("{}:{}", my_nat.public_ip, my_nat.public_port),
                        "Created punch socket"
                    );
                    punch_socket = Some(socket);
                }
                Err(error) => {
                    send_error_reply(&mut stream, Some(my_nat), method).await?;
                    return Err(error);
                }
            }
        }
        NatType::SymmetricEasyInc | NatType::SymmetricEasyDec => {
            let incremental = server_nat.nat_type == NatType::SymmetricEasyInc;
            match holepunch::create_array(&context.stun_servers, incremental).await {
                Ok((created, advertised, public_ip)) => {
                    array = Some(created);
                    window = advertised;
                    my_nat.public_ip = public_ip;
                    if let Some(port) = rendezvous_port(window, incremental) {
                        my_nat.public_port = port;
                    }
                    tracing::info!(
                        client = %client_label,
                        window = ?window,
                        "Created punch socket array"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        client = %client_label,
                        %error,
                        "could not create the punch socket array; treating NAT as hard-symmetric"
                    );
                    my_nat.nat_type = NatType::SymmetricHard;
                    my_nat.public_port = 0;
                    window = f2p_proto::signal::PortWindow::NONE;
                    method = determine_punch_method(client.endpoint.nat_type, my_nat.nat_type);
                    tracing::info!(
                        client = %client_label,
                        ?method,
                        "Hole-punch method changed after array failure"
                    );
                    if method == PunchMethod::None {
                        send_error_reply(&mut stream, Some(my_nat), method).await?;
                        return Err(Error::Protocol(
                            "no viable punch method after array failure".into(),
                        ));
                    }
                }
            }
        }
        NatType::SymmetricHard => {}
        NatType::Unknown => {
            send_error_reply(&mut stream, Some(server_nat), PunchMethod::None).await?;
            return Err(Error::Protocol("unknown server NAT type".into()));
        }
    }

    let reply = ServerReply {
        endpoint: NatEndpoint {
            nat_type: my_nat.nat_type,
            public_ip: my_nat.public_ip,
            public_port: my_nat.public_port,
        },
        window,
        method,
        token,
        error: false,
    };
    holepunch::send_server_reply(&mut stream, &reply).await?;
    holepunch::send_ready(
        &mut stream,
        &PunchReady {
            error: false,
            code: 0,
        },
    )
    .await?;
    tracing::info!(
        client = %client_label,
        ?method,
        tid = client.tid,
        "Signaling complete, punch started"
    );
    drop(stream);
    drop(signaling_guard);
    if let Err(error) = run_server_punch(
        peer,
        client,
        my_nat,
        window,
        method,
        token,
        punch_socket,
        array,
        relayed,
        context,
        guard,
    )
    .await
    {
        tracing::error!(
            client = %client_label,
            %error,
            "Hole punch or direct QUIC failed"
        );
    }
    Ok(())
}

/// Hard-symmetric punching probes random ports and never dials the signaled
/// endpoint port, so zero is valid only for that NAT type without a window.
fn valid_signaled_endpoint(endpoint: NatEndpoint, window: f2p_proto::signal::PortWindow) -> bool {
    endpoint.public_port != 0 || (endpoint.nat_type == NatType::SymmetricHard && window.is_none())
}

fn is_punchable_target(ip: Ipv4Addr, observed: Option<IpAddr>, allow_private: bool) -> bool {
    if is_private_or_cgnat(ip) {
        return allow_private
            || observed
                .map(|address| match address {
                    IpAddr::V4(address) => is_private_or_cgnat(address) || address.is_loopback(),
                    IpAddr::V6(address) => address.is_loopback(),
                })
                .unwrap_or(false);
    }
    is_global_unicast(ip)
}

/// RFC1918 plus the carrier-grade NAT range, which deployments on mobile and
/// many last-mile networks actually see.
pub(crate) fn is_private_or_cgnat(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_private() || (octets[0] == 100 && (64..=127).contains(&octets[1]))
}

/// True for addresses that may be routed on the public Internet. The standard
/// library only exposes this behind an unstable feature, so the shared,
/// documentation, benchmark and reserved ranges are listed explicitly.
pub(crate) fn is_global_unicast(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    !(ip.is_unspecified()
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || octets[0] == 0
        || octets[0] >= 240
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99)
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113))
}

fn observed_ip(address: &f2p_net::Multiaddr) -> Option<IpAddr> {
    address.iter().find_map(|protocol| match protocol {
        f2p_net::Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
        f2p_net::Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
        _ => None,
    })
}

async fn send_error_reply(
    stream: &mut BoxedStream,
    nat: Option<NatInfo>,
    method: PunchMethod,
) -> crate::Result<()> {
    let nat = nat.unwrap_or(NatInfo {
        nat_type: NatType::Unknown,
        public_ip: std::net::Ipv4Addr::UNSPECIFIED,
        public_port: 0,
    });
    let reply = ServerReply {
        endpoint: NatEndpoint {
            nat_type: nat.nat_type,
            public_ip: nat.public_ip,
            public_port: nat.public_port,
        },
        window: f2p_proto::signal::PortWindow::NONE,
        method,
        token: [0u8; TOKEN_LEN],
        error: true,
    };
    holepunch::send_server_reply(stream, &reply).await
}

#[allow(clippy::too_many_arguments)]
async fn run_server_punch(
    peer: f2p_net::PeerId,
    client: f2p_proto::signal::NatInfoMessage,
    server_nat: NatInfo,
    window: f2p_proto::signal::PortWindow,
    method: PunchMethod,
    token: [u8; TOKEN_LEN],
    punch_socket: Option<tokio::net::UdpSocket>,
    array: Option<SocketArray>,
    relayed: bool,
    context: Arc<ServerContext>,
    guard: PunchGuard,
) -> crate::Result<()> {
    let client_label = f2p_net::short_peer_id(&peer);
    let client_addr = SocketAddr::new(
        IpAddr::V4(client.endpoint.public_ip),
        client.endpoint.public_port,
    );
    let budget = if relayed {
        RELAYED_PUNCH_DATAGRAMS
    } else {
        MAX_PUNCH_DATAGRAMS
    };
    tracing::info!(
        client = %client_label,
        ?method,
        remote = %client_addr,
        "Starting hole punch"
    );
    tracing::debug!(
        client = %client_label,
        client_nat = ?client.endpoint.nat_type,
        server_nat = ?server_nat.nat_type,
        client_window = ?client.window,
        local_window = ?window,
        client_addr = %client_addr,
        "punch state"
    );

    let punched = tokio::select! {
        biased;
        _ = context.cancel.cancelled() => return Ok(()),
        result = async move {
            let punched = match method {
                PunchMethod::ConeToCone => {
                    let socket = punch_socket
                        .ok_or_else(|| Error::Protocol("cone-to-cone punch without a socket".into()))?;
                    punch_cone_to_cone(socket, client_addr, client.tid, PUNCH_TIMEOUT).await?
                }
                PunchMethod::SymToCone => {
                    if server_nat.nat_type.is_symmetric() {
                        let rendezvous =
                            rendezvous_port(window, server_nat.nat_type == NatType::SymmetricEasyInc);
                        punch_sym_to_cone_with_budget(
                            array,
                            client_addr,
                            client.tid,
                            PUNCH_TIMEOUT,
                            rendezvous,
                            budget,
                        )
                        .await?
                    } else {
                        let socket = punch_socket.ok_or_else(|| {
                            Error::Protocol("cone side of the punch without a socket".into())
                        })?;
                        punch_cone_to_sym_with_budget(
                            socket,
                            client_addr,
                            client.window,
                            client.endpoint.nat_type == NatType::SymmetricEasyInc,
                            client.tid,
                            PUNCH_TIMEOUT,
                            budget,
                        )
                        .await?
                    }
                }
                PunchMethod::EasySymToEasySym => {
                    let array = array.ok_or_else(|| {
                        Error::Protocol("easy-symmetric punch without a socket array".into())
                    })?;
                    let rendezvous =
                        rendezvous_port(window, server_nat.nat_type == NatType::SymmetricEasyInc);
                    punch_both_easy_with_budget(
                        array,
                        client.endpoint.public_ip,
                        client.endpoint.public_port,
                        client.endpoint.nat_type == NatType::SymmetricEasyInc,
                        client.window,
                        client.tid,
                        PUNCH_TIMEOUT,
                        rendezvous,
                        budget,
                    )
                    .await?
                }
                PunchMethod::None => return Err(Error::Protocol("no punch method".into())),
            };
            Ok::<_, Error>(punched)
        } => result?,
    };

    // The punch budget covers the unauthenticated UDP work only. Acquiring the
    // direct slot before waiting for QUIC bounds pending handshakes without
    // holding a punch slot for the whole timeout.
    let local = punched
        .socket
        .local_addr()
        .map(|address| address.to_string())
        .unwrap_or_else(|_| "-".into());
    tracing::info!(
        client = %client_label,
        local = %local,
        remote = %punched.remote,
        "Hole punch succeeded"
    );
    drop(guard);
    let direct = context.begin_direct(peer)?;
    let endpoint = DirectEndpoint::listen(punched.socket, token)?;
    let connection = tokio::select! {
        biased;
        _ = context.cancel.cancelled() => return Ok(()),
        result = endpoint.accept(token) => result?,
    };
    tracing::info!(
        client = %client_label,
        "Direct QUIC connection authenticated"
    );
    handle_direct_connection(connection, peer, context, direct).await
}

async fn handle_direct_connection(
    connection: QuicConnection,
    peer: f2p_net::PeerId,
    context: Arc<ServerContext>,
    direct: PeerGuard,
) -> crate::Result<()> {
    let _direct = direct;
    let client_label = f2p_net::short_peer_id(&peer);
    tracing::info!(client = %client_label, "Handling direct QUIC connection");
    let mut control_seen = false;
    let control_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let connection_cancel = CancellationToken::new();
    let authenticated = Arc::new(AtomicUsize::new(0));
    let mut tasks = JoinSet::new();

    loop {
        tokio::select! {
            _ = connection_cancel.cancelled() => break,
            _ = context.cancel.cancelled(), if !control_seen => {
                tracing::debug!(
                    client = %client_label,
                    "direct QUIC connection cancelled before a control stream"
                );
                break;
            }
            _ = tokio::time::sleep_until(control_deadline), if !control_seen => {
                tracing::debug!(
                    client = %client_label,
                    "direct QUIC connection never opened a control stream"
                );
                break;
            }
            accepted = accept_stream(&connection) => {
                let (kind, stream) = match accepted {
                    Ok(value) => value,
                    Err(f2p_punch::Error::Timeout(_)) => {
                        // One slow stream must not tear down a healthy
                        // connection; the connection-level errors still end
                        // the loop.
                        tracing::debug!(
                            client = %client_label,
                            "direct stream type timed out"
                        );
                        continue;
                    }
                    Err(error) => {
                        tracing::debug!(
                            client = %client_label,
                            %error,
                            "direct QUIC stream loop ended"
                        );
                        break;
                    }
                };
                match kind {
                    STREAM_CONTROL => {
                        control_seen = true;
                        tracing::info!(client = %client_label, "New QUIC control stream");
                        // Data stays blocked until this connection's control
                        // stream completes the password handshake.
                        let context = context.clone();
                        let direct = DirectSession {
                            authenticated: authenticated.clone(),
                            close: connection_cancel.clone(),
                        };
                        let task_client = client_label.clone();
                        tasks.spawn(async move {
                            let stream: BoxedStream = Box::new(stream);
                            if let Err(error) =
                                run_control_session(peer, stream, context, Some(direct)).await
                            {
                                tracing::debug!(
                                    client = %task_client,
                                    %error,
                                    "direct control session ended"
                                );
                            }
                        });
                    }
                    STREAM_DATA | STREAM_DATA_ZSTD => {
                        if authenticated.load(Ordering::Acquire) == 0 {
                            tracing::warn!(
                                client = %client_label,
                                "Rejecting unauthenticated direct data"
                            );
                            continue;
                        }
                        let guard = match context.begin_data(peer) {
                            Ok(guard) => guard,
                            Err(error) => {
                                tracing::debug!(
                                    client = %client_label,
                                    %error,
                                    "rejecting a direct data stream"
                                );
                                continue;
                            }
                        };
                        let zstd = kind == STREAM_DATA_ZSTD;
                        let context = context.clone();
                        let session_cancel = connection_cancel.clone();
                        let task_client = client_label.clone();
                        tasks.spawn(async move {
                            let _guard = guard;
                            let stream: BoxedStream = Box::new(stream);
                            if let Err(error) =
                                handle_data_stream(peer, stream, zstd, context, session_cancel).await
                            {
                                tracing::debug!(
                                    client = %task_client,
                                    %error,
                                    "direct data stream ended"
                                );
                            }
                        });
                    }
                    _ => {
                        tracing::warn!(
                            client = %client_label,
                            kind = kind,
                            "unknown direct stream type"
                        );
                    }
                }
            }
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = joined {
                    tracing::debug!(
                        client = %client_label,
                        %error,
                        "direct stream task ended abnormally"
                    );
                }
            }
        }
    }

    connection_cancel.cancel();
    // Give queued stream frames such as a shutdown notice time to leave before
    // the connection-level close is sent.
    tokio::time::sleep(Duration::from_millis(100)).await;
    connection.close(0u32.into(), b"session closed");
    // Closing the connection ends every stream; let control sessions run their
    // cleanup (session entry, tag, disconnect) before aborting stragglers.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    tracing::info!(client = %client_label, "Direct QUIC connection closed");
    Ok(())
}

fn spawn_acceptor(
    mut streams: f2p_net::InboundStreams,
    sender: mpsc::Sender<f2p_net::InboundStream>,
    protocol: &'static str,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(inbound) = streams.next().await {
            if sender.send(inbound).await.is_err() {
                break;
            }
        }
        tracing::debug!(protocol = protocol, "accept loop ended");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_signaled_port_is_only_valid_for_hard_symmetric_without_window() {
        let hard = NatEndpoint {
            nat_type: NatType::SymmetricHard,
            public_ip: Ipv4Addr::LOCALHOST,
            public_port: 0,
        };
        assert!(valid_signaled_endpoint(
            hard,
            f2p_proto::signal::PortWindow::NONE
        ));
        assert!(!valid_signaled_endpoint(
            hard,
            f2p_proto::signal::PortWindow {
                base: 40_000,
                count: 25
            }
        ));
        for nat_type in [
            NatType::Cone,
            NatType::SymmetricEasyInc,
            NatType::SymmetricEasyDec,
        ] {
            assert!(!valid_signaled_endpoint(
                NatEndpoint { nat_type, ..hard },
                f2p_proto::signal::PortWindow::NONE
            ));
        }
        assert!(valid_signaled_endpoint(
            NatEndpoint {
                public_port: 40_000,
                ..hard
            },
            f2p_proto::signal::PortWindow::NONE
        ));
    }

    #[test]
    fn nat_refresh_is_demand_driven_and_coalesced() {
        let cache = NatCache::default();
        let take_refresh = || std::pin::pin!(cache.refresh.notified()).enable();
        let now = tokio::time::Instant::now();
        let mut info = NatInfo {
            nat_type: NatType::Cone,
            public_ip: Ipv4Addr::LOCALHOST,
            public_port: 4000,
        };
        assert!(cache.get(now).is_none());
        cache.update(info, now);
        let due = now + NAT_REFRESH_INTERVAL;
        assert_eq!(
            cache
                .get(due - Duration::from_millis(1))
                .unwrap()
                .public_port,
            4000
        );
        assert!(!take_refresh());
        assert_eq!(cache.get(due).unwrap().public_port, 4000);
        assert!(take_refresh());
        assert_eq!(cache.get(due).unwrap().public_port, 4000);
        assert!(!take_refresh());
        info.public_port = 5000;
        cache.update(info, due);
        assert_eq!(cache.get(due).unwrap().public_port, 5000);
    }

    #[tokio::test]
    async fn nat_cache_wait_returns_once_detection_completes() {
        let cache = Arc::new(NatCache::default());
        assert!(cache.wait_known(Duration::from_millis(20)).await.is_none());
        let waiter = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.wait_known(Duration::from_secs(1)).await })
        };
        tokio::task::yield_now().await;
        cache.update(
            NatInfo {
                nat_type: NatType::Cone,
                public_ip: Ipv4Addr::LOCALHOST,
                public_port: 4000,
            },
            tokio::time::Instant::now(),
        );
        let info = waiter.await.unwrap().expect("detection result");
        assert_eq!(info.nat_type, NatType::Cone);
    }

    #[test]
    fn private_targets_need_an_opt_in_or_a_private_observer() {
        let private = Ipv4Addr::new(10, 1, 2, 3);
        let public = Ipv4Addr::new(8, 8, 8, 8);
        let public_observer = IpAddr::V4(public);
        let private_observer = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2));
        assert!(is_punchable_target(public, Some(public_observer), false));
        assert!(!is_punchable_target(private, Some(public_observer), false));
        assert!(is_punchable_target(private, Some(private_observer), false));
        assert!(is_punchable_target(private, Some(public_observer), true));
        assert!(!is_punchable_target(Ipv4Addr::LOCALHOST, None, true));
        assert!(!is_punchable_target(
            Ipv4Addr::new(100, 64, 0, 1),
            None,
            false
        ));
        assert!(is_punchable_target(
            Ipv4Addr::new(100, 64, 0, 1),
            None,
            true
        ));
        assert!(!is_punchable_target(
            Ipv4Addr::new(192, 0, 2, 1),
            None,
            false
        ));
    }
}
