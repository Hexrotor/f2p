//! Connection, stream and memory limits for a node.
//!
//! The resource manager uses fixed limits derived from auto-scaled defaults.
//! See [`ResourceManager::limits`] for the effective values.
//!
//! * **Connections** — The swarm checks incoming connections before the
//!   handshake and outgoing connections before dialing. These checks include
//!   per-IP connection limits and connection rate limits.
//! * **Streams** — `RawStreams` consults
//!   [`ResourceManager::open_stream`] before handing an inbound substream to a
//!   handler; a blocked stream is reset with `StreamResourceLimitExceeded`.
//!
//! * **Memory** — [`ResourceManager::reserve_memory`] accounts for explicit
//!   reservations only. Buffers allocated internally by rust-libp2p transports
//!   do not count towards this limit.

mod admission;
mod scope;
#[cfg(test)]
mod tests;

pub(crate) use admission::{ConnLimiter, RateLimiter};
use scope::{ConnScope, Scope};
pub use scope::{ScopeStat, StreamScope};

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Instant,
};

use libp2p::{
    Multiaddr, PeerId,
    swarm::{
        ConnectionDenied, ConnectionId, NetworkBehaviour, THandler, THandlerInEvent,
        THandlerOutEvent, ToSwarm,
    },
};

pub use crate::rcmgr_limits::{
    BaseLimit, BaseLimitIncrease, ConcreteLimitConfig, DEFAULT_LIMITS, LimitPair, LimitVal,
    LimitVal64, ResourceLimits, ScalingLimitConfig, UNLIMITED, UNLIMITED64, auto_scale, scale,
};

/// Direction of a connection or stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Inbound,
    Outbound,
}

pub struct ResourceManager {
    limits: ConcreteLimitConfig,
    system: Arc<Scope>,
    transient: Arc<Scope>,
    conn_limiter: Arc<Mutex<ConnLimiter>>,
    rate_limiter: Mutex<RateLimiter>,
    peers: Mutex<HashMap<PeerId, Arc<Scope>>>,
    /// Live connections. The connection scope lives as long as the transport
    /// connection; the swarm emits `ConnectionClosed` (or
    /// `DialFailure`/`ListenFailure`) with the same id, so storing the scope
    /// under that id is the equivalent lifetime.
    conns: Mutex<HashMap<ConnectionId, ConnScope>>,
}

impl Default for ResourceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceManager {
    /// Create a manager over the auto-scaled default limits.
    pub fn new() -> Self {
        Self::with_limits(auto_scale())
    }

    pub(crate) fn with_limits(limits: ConcreteLimitConfig) -> Self {
        let system = Scope::new(limits.system, vec![]);
        let transient = Scope::new(limits.transient, vec![system.clone()]);
        Self {
            limits,
            system,
            transient,
            conn_limiter: Arc::new(Mutex::new(ConnLimiter::new())),
            rate_limiter: Mutex::new(RateLimiter::new()),
            peers: Mutex::new(HashMap::new()),
            conns: Mutex::new(HashMap::new()),
        }
    }

    pub fn limits(&self) -> &ConcreteLimitConfig {
        &self.limits
    }

    fn peer_scope(&self, peer: PeerId) -> Arc<Scope> {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        peers
            .entry(peer)
            .or_insert_with(|| Scope::new(self.limits.peer, vec![self.system.clone()]))
            .clone()
    }

    /// Admit a connection: rate limit, then the per-IP/per-subnet count, then
    /// the scope chain.
    ///
    /// `usefd` says whether the transport charges a file descriptor: TCP
    /// does, QUIC does not.
    fn open_connection(
        &self,
        id: ConnectionId,
        dir: Direction,
        usefd: bool,
        endpoint: &Multiaddr,
    ) -> Result<(), String> {
        let ip = multiaddr_ip(endpoint);
        if let Some(ip) = ip {
            if !self
                .rate_limiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .allow(ip, Instant::now())
            {
                return Err("rate limit exceeded".into());
            }
            if !self
                .conn_limiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add(ip)
            {
                return Err(format!("connections per ip limit exceeded for {endpoint}"));
            }
        }
        let scope = Scope::new(
            self.limits.conn,
            vec![self.transient.clone(), self.system.clone()],
        );
        if let Err(e) = scope.add_conn(dir, usefd) {
            if let Some(ip) = ip {
                self.conn_limiter
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(ip);
            }
            return Err(e);
        }
        self.conns.lock().unwrap_or_else(|e| e.into_inner()).insert(
            id,
            ConnScope::new(scope, dir, usefd, ip, self.conn_limiter.clone()),
        );
        Ok(())
    }

    /// Once the handshake names the peer, the connection's charge moves from
    /// the connection scope and the transient scope to the peer scope; the
    /// edges become `{peer, system}`.
    ///
    /// Before this runs, a connection only counts against the transient and
    /// system budgets; the per-peer connection limit (8 by default) stays
    /// unused. A peer whose scope refuses the charge fails the connection.
    fn set_peer(&self, id: ConnectionId, peer: PeerId) -> Result<(), String> {
        let peer_scope = self.peer_scope(peer);
        let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(conn) = conns.get_mut(&id) else {
            return Ok(());
        };
        if conn.peer.is_some() {
            return Ok(());
        }
        conn.scope.charge_peer(&peer_scope, conn.dir, conn.usefd)?;
        conn.peer = Some(peer_scope);
        Ok(())
    }

    /// Charge a stream to the peer scope, then `transient`, then `system`.
    ///
    /// Hold the returned scope for the lifetime of the stream. Dropping it
    /// releases the stream's slot in all three scopes.
    pub fn open_stream(&self, peer: PeerId, dir: Direction) -> Result<StreamScope, crate::Error> {
        let peer_scope = self.peer_scope(peer);
        let stream = Scope::new(
            self.limits.stream,
            vec![peer_scope, self.transient.clone(), self.system.clone()],
        );
        stream
            .add_stream(dir)
            .map_err(crate::Error::ResourceLimitExceeded)?;
        Ok(StreamScope::new(stream, dir))
    }

    /// Reserve memory on the system scope for callers that explicitly charge
    /// buffers; the transport stack does not report its internal allocations.
    pub fn reserve_memory(&self, size: i64, prio: u8) -> Result<(), crate::Error> {
        self.system
            .reserve_memory(size, prio)
            .map_err(crate::Error::ResourceLimitExceeded)
    }

    pub fn release_memory(&self, size: i64) {
        self.system.release_memory(size);
    }

    pub fn system_stat(&self) -> ScopeStat {
        self.system.stat()
    }

    /// Garbage-collect peer scopes: a peer scope with no reference, no
    /// stream, no connection and no FD is dropped, so the map does not grow
    /// with every peer ever seen.
    ///
    /// The sweep runs on a one-minute ticker and skips sticky peers; nothing
    /// in this crate marks a peer sticky, so no entry is skipped. An unused
    /// scope also requires no child references, because a child scope holds a
    /// reference between its creation and its first charge. Here that counter
    /// is the `Arc` strong count: the map holds one, and every live child
    /// scope's `parents` holds another until its `Done`. Dropping the map
    /// entry while a child still points at the scope would give the peer a
    /// fresh budget on the next `peer_scope()` call while the old scope still
    /// governs the live children — a limit bypass.
    pub fn gc(&self) {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        peers.retain(|_, scope| {
            scope.stat() != ScopeStat::default() || std::sync::Arc::strong_count(scope) > 1
        });
    }

    #[cfg(test)]
    fn peer_count(&self) -> usize {
        self.peers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

fn multiaddr_ip(addr: &Multiaddr) -> Option<IpAddr> {
    // An address without a leading IP yields no address at all, so the scope
    // opens uncharged rather than being refused.
    crate::multiaddr_ext::to_ip(addr)
}

/// Whether the transport charges a file descriptor: `true` for TCP, `false`
/// for QUIC.
fn uses_fd(addr: &Multiaddr) -> bool {
    !addr.iter().any(|p| {
        matches!(
            p,
            libp2p::multiaddr::Protocol::Quic
                | libp2p::multiaddr::Protocol::QuicV1
                | libp2p::multiaddr::Protocol::WebTransport
                | libp2p::multiaddr::Protocol::WebRTCDirect
        )
    })
}

/// The `NetworkBehaviour` half. The derive macro runs
/// `handle_pending_inbound_connection` on every field, so putting this in
/// [`crate::behaviour::Behaviour`] is what intercepts every inbound
/// connection.
///
/// Crate-only, because the trait would otherwise put
/// `Poll`/`Context`/`THandler`/`ToSwarm` on the documented surface.
/// [`ResourceManager`] is the type callers use.
#[derive(Default)]
pub(crate) struct Rcmgr {
    inner: Arc<ResourceManager>,
}

impl Rcmgr {
    pub(crate) fn new() -> Self {
        Self::with_manager(ResourceManager::new())
    }

    pub(crate) fn with_manager(manager: ResourceManager) -> Self {
        Self {
            inner: Arc::new(manager),
        }
    }

    pub(crate) fn inner(&self) -> Arc<ResourceManager> {
        self.inner.clone()
    }

    /// Run the periodic garbage collection.
    pub(crate) fn gc(&self) {
        self.inner.gc();
    }
}

impl NetworkBehaviour for Rcmgr {
    type ConnectionHandler = libp2p::swarm::dummy::ConnectionHandler;
    type ToSwarm = ();

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _local_addr: &Multiaddr,
        _remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        // The security handshake named the peer: charge it to the peer
        // scope. A refusal closes the connection with
        // `ResourceLimitExceeded`.
        self.inner
            .set_peer(connection_id, peer)
            .map_err(ConnectionDenied::new)?;
        Ok(libp2p::swarm::dummy::ConnectionHandler)
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _addr: &Multiaddr,
        _role_override: libp2p::core::Endpoint,
        _port_use: libp2p::core::transport::PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner
            .set_peer(connection_id, peer)
            .map_err(ConnectionDenied::new)?;
        Ok(libp2p::swarm::dummy::ConnectionHandler)
    }

    fn on_connection_handler_event(
        &mut self,
        _peer_id: PeerId,
        _connection_id: ConnectionId,
        _event: THandlerOutEvent<Self>,
    ) {
    }

    fn poll(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        std::task::Poll::Pending
    }

    /// Charge an inbound connection before the handshake: a blocked accept
    /// closes the socket and moves on.
    ///
    /// The `usefd` flag follows the transport: the QUIC listener charges no
    /// file descriptor and TCP does. The multiaddr is the only signal the
    /// swarm gives here, so a `/quic` address is treated as QUIC.
    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        _local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.inner
            .open_connection(
                connection_id,
                Direction::Inbound,
                uses_fd(remote_addr),
                remote_addr,
            )
            .map_err(ConnectionDenied::new)
    }

    /// Charge an outbound connection before the transport dials.
    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        _maybe_peer: Option<PeerId>,
        addresses: &[Multiaddr],
        _effective_role: libp2p::core::Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        let endpoint = addresses.first().cloned().unwrap_or_else(Multiaddr::empty);
        self.inner
            .open_connection(
                connection_id,
                Direction::Outbound,
                uses_fd(&endpoint),
                &endpoint,
            )
            .map_err(ConnectionDenied::new)?;
        Ok(vec![])
    }

    fn on_swarm_event(&mut self, event: libp2p::swarm::FromSwarm) {
        // The connection scope is released when the connection is closed.
        // The swarm emits `ConnectionClosed` for established ones; a dial that
        // fails after `handle_pending_*` emits `DialFailure`/`ListenFailure`
        // with the same id, so both are released.
        let id = match &event {
            libp2p::swarm::FromSwarm::ConnectionClosed(e) => Some(e.connection_id),
            libp2p::swarm::FromSwarm::DialFailure(e) => Some(e.connection_id),
            libp2p::swarm::FromSwarm::ListenFailure(e) => Some(e.connection_id),
            _ => None,
        };
        if let Some(id) = id {
            self.inner
                .conns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
    }
}
