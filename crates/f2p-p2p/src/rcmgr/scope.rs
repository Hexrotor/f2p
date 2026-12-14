//! The resource scope accounting: the counters, the limit checks, and the
//! parent-edge charging/unwinding.

use std::sync::{Arc, Mutex};

use super::{BaseLimit, ConnLimiter, Direction};
use std::net::IpAddr;

/// Per-scope resource counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScopeStat {
    pub memory: i64,
    pub num_streams_inbound: usize,
    pub num_streams_outbound: usize,
    pub num_conns_inbound: usize,
    pub num_conns_outbound: usize,
    pub num_fd: usize,
}

/// A connection's accounting. Dropping it releases the scope chain and the
/// per-IP count.
pub(super) struct ConnScope {
    pub(super) scope: Arc<Scope>,
    pub(super) dir: Direction,
    /// Whether this connection charged a file descriptor: TCP does, QUIC does
    /// not.
    pub(super) usefd: bool,
    ip: Option<IpAddr>,
    limiter: Arc<Mutex<ConnLimiter>>,
    /// `set_peer` moves the charge from `{transient, system}` to
    /// `{peer, system}` once the handshake names the peer. Until that happens
    /// the connection only counts against the transient budget.
    pub(super) peer: Option<Arc<Scope>>,
}

impl ConnScope {
    pub(super) fn new(
        scope: Arc<Scope>,
        dir: Direction,
        usefd: bool,
        ip: Option<IpAddr>,
        limiter: Arc<Mutex<ConnLimiter>>,
    ) -> Self {
        Self {
            scope,
            dir,
            usefd,
            ip,
            limiter,
            peer: None,
        }
    }
}

impl Drop for ConnScope {
    fn drop(&mut self) {
        // Release along the edges the scope currently has: `{transient,
        // system}` before `set_peer`, `{peer, system}` after. Using
        // `remove_conn` here would release the transient charge twice — once
        // here and once when `charge_peer` moved it.
        self.scope
            .remove_conn_charged(self.dir, self.usefd, self.peer.as_deref());
        if let Some(ip) = self.ip {
            self.limiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(ip);
        }
    }
}

/// A stream's accounting.
///
/// Dropping it is `Done()`: the charge is returned to the stream scope, the
/// peer scope, `transient` and `system`. [`StreamScope::done`] does the same
/// explicitly, and both are idempotent.
pub struct StreamScope {
    scope: Arc<Scope>,
    dir: Direction,
    done: bool,
}

impl std::fmt::Debug for StreamScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamScope")
            .field("dir", &self.dir)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl StreamScope {
    pub(super) fn new(scope: Arc<Scope>, dir: Direction) -> Self {
        Self {
            scope,
            dir,
            done: false,
        }
    }

    /// End the span and release the charge. Safe to call more than once.
    pub fn done(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.scope.remove_stream(self.dir);
    }

    /// This scope's own counters, so while the span is live it reports one
    /// stream in the scope's direction.
    pub fn stat(&self) -> ScopeStat {
        self.scope.stat()
    }
}

impl Drop for StreamScope {
    fn drop(&mut self) {
        self.done();
    }
}

/// The counters plus the limit they are checked against.
#[derive(Debug)]
pub(super) struct Resources {
    limit: BaseLimit,
    stat: ScopeStat,
}

impl Resources {
    pub(super) fn new(limit: BaseLimit) -> Self {
        Self {
            limit,
            stat: ScopeStat::default(),
        }
    }

    /// The threshold is `limit * (1 + prio) / 256`, so priority 255 always
    /// gets the full limit and priority 0 gets 1/256 of it. `i64::MAX` means
    /// unlimited.
    pub(super) fn check_memory(&self, rsvp: i64, prio: u8) -> Result<(), String> {
        if rsvp < 0 {
            return Err(format!("can't reserve negative memory. rsvp={rsvp}"));
        }
        if self.limit.memory == i64::MAX {
            return Ok(());
        }
        let newmem = self.stat.memory.saturating_add(rsvp);
        let threshold = (self.limit.memory as i128 * (1 + prio as i128) / 256) as i64;
        if newmem > threshold {
            return Err(format!(
                "memory limit exceeded: current={} attempted={} limit={} priority={}",
                self.stat.memory, rsvp, self.limit.memory, prio
            ));
        }
        Ok(())
    }

    pub(super) fn reserve_memory(&mut self, size: i64, prio: u8) -> Result<(), String> {
        self.check_memory(size, prio)?;
        self.stat.memory += size;
        Ok(())
    }

    pub(super) fn release_memory(&mut self, size: i64) {
        self.stat.memory = (self.stat.memory - size).max(0);
    }

    /// Direction first, then the total.
    pub(super) fn add_streams(&mut self, incount: usize, outcount: usize) -> Result<(), String> {
        if incount > 0 && self.stat.num_streams_inbound + incount > self.limit.streams_inbound {
            return Err(format!(
                "cannot reserve inbound stream: current={} attempted={} limit={}",
                self.stat.num_streams_inbound, incount, self.limit.streams_inbound
            ));
        }
        if outcount > 0 && self.stat.num_streams_outbound + outcount > self.limit.streams_outbound {
            return Err(format!(
                "cannot reserve outbound stream: current={} attempted={} limit={}",
                self.stat.num_streams_outbound, outcount, self.limit.streams_outbound
            ));
        }
        let total =
            self.stat.num_streams_inbound + incount + self.stat.num_streams_outbound + outcount;
        if total > self.limit.streams {
            return Err(format!(
                "cannot reserve stream: current={} attempted={} limit={}",
                self.stat.num_streams_inbound + self.stat.num_streams_outbound,
                incount + outcount,
                self.limit.streams
            ));
        }
        self.stat.num_streams_inbound += incount;
        self.stat.num_streams_outbound += outcount;
        Ok(())
    }

    pub(super) fn remove_streams(&mut self, incount: usize, outcount: usize) {
        self.stat.num_streams_inbound = self.stat.num_streams_inbound.saturating_sub(incount);
        self.stat.num_streams_outbound = self.stat.num_streams_outbound.saturating_sub(outcount);
    }

    /// Direction, total, then FD.
    pub(super) fn add_conns(
        &mut self,
        incount: usize,
        outcount: usize,
        fdcount: usize,
    ) -> Result<(), String> {
        if incount > 0 && self.stat.num_conns_inbound + incount > self.limit.conns_inbound {
            return Err(format!(
                "cannot reserve inbound connection: current={} attempted={} limit={}",
                self.stat.num_conns_inbound, incount, self.limit.conns_inbound
            ));
        }
        if outcount > 0 && self.stat.num_conns_outbound + outcount > self.limit.conns_outbound {
            return Err(format!(
                "cannot reserve outbound connection: current={} attempted={} limit={}",
                self.stat.num_conns_outbound, outcount, self.limit.conns_outbound
            ));
        }
        let total = self.stat.num_conns_inbound + incount + self.stat.num_conns_outbound + outcount;
        if total > self.limit.conns {
            return Err(format!(
                "cannot reserve connection: current={} attempted={} limit={}",
                self.stat.num_conns_inbound + self.stat.num_conns_outbound,
                incount + outcount,
                self.limit.conns
            ));
        }
        if fdcount > 0 && self.stat.num_fd + fdcount > self.limit.fd {
            return Err(format!(
                "cannot reserve file descriptor: current={} attempted={} limit={}",
                self.stat.num_fd, fdcount, self.limit.fd
            ));
        }
        self.stat.num_conns_inbound += incount;
        self.stat.num_conns_outbound += outcount;
        self.stat.num_fd += fdcount;
        Ok(())
    }

    pub(super) fn remove_conns(&mut self, incount: usize, outcount: usize, fdcount: usize) {
        self.stat.num_conns_inbound = self.stat.num_conns_inbound.saturating_sub(incount);
        self.stat.num_conns_outbound = self.stat.num_conns_outbound.saturating_sub(outcount);
        self.stat.num_fd = self.stat.num_fd.saturating_sub(fdcount);
    }
}

/// Scope edges: a scope charges itself, then every parent (`transient →
/// system`, `conn → {transient, system}`, `stream → {peer, transient,
/// system}`).
pub(super) struct Scope {
    own: Mutex<Resources>,
    parents: Vec<Arc<Scope>>,
}

impl Scope {
    pub(super) fn new(limit: BaseLimit, parents: Vec<Arc<Scope>>) -> Arc<Self> {
        Arc::new(Self {
            own: Mutex::new(Resources::new(limit)),
            parents,
        })
    }

    pub(super) fn add_conn(&self, dir: Direction, usefd: bool) -> Result<(), String> {
        let (i, o, fd) = conn_inc(dir, usefd);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_conns(i, o, fd)?;
        for (reserved, p) in self.parents.iter().enumerate() {
            if p.add_conn_for_child(dir, usefd).is_err() {
                for p in &self.parents[..reserved] {
                    p.remove_conn_for_child(dir, usefd);
                }
                self.own
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_conns(i, o, fd);
                return Err("blocked connection from constraining edge".into());
            }
        }
        Ok(())
    }

    fn add_conn_for_child(&self, dir: Direction, usefd: bool) -> Result<(), String> {
        let (i, o, fd) = conn_inc(dir, usefd);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_conns(i, o, fd)
    }

    fn remove_conn_for_child(&self, dir: Direction, usefd: bool) {
        let (i, o, fd) = conn_inc(dir, usefd);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_conns(i, o, fd);
    }

    /// The connection's charge moves from the transient scope to the peer
    /// scope, and the edges become `{peer, system}` — the system charge is
    /// untouched, because the scope's own reserve already passed through it
    /// in both shapes.
    pub(super) fn charge_peer(
        &self,
        peer: &Scope,
        dir: Direction,
        usefd: bool,
    ) -> Result<(), String> {
        peer.add_conn_for_child(dir, usefd)?;
        // Release the transient charge.
        if let Some(transient) = self.parents.first() {
            transient.remove_conn_for_child(dir, usefd);
        }
        Ok(())
    }

    /// Release a connection charge along the scope's **current** edge list:
    /// `{transient, system}` before `set_peer`, `{peer, system}` after. The
    /// unwind walks whatever edges the scope holds at the time, so the list is
    /// a parameter here.
    pub(super) fn remove_conn_charged(&self, dir: Direction, usefd: bool, peer: Option<&Scope>) {
        let (i, o, fd) = conn_inc(dir, usefd);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_conns(i, o, fd);
        match peer {
            Some(p) => {
                p.remove_conn_for_child(dir, usefd);
                // `system` is the second edge in both shapes.
                if let Some(system) = self.parents.get(1) {
                    system.remove_conn_for_child(dir, usefd);
                }
            }
            None => {
                for p in &self.parents {
                    p.remove_conn_for_child(dir, usefd);
                }
            }
        }
    }

    pub(super) fn add_stream(&self, dir: Direction) -> Result<(), String> {
        let (i, o) = stream_inc(dir);
        // The `stream` limit is `streams_inbound: 1` etc., so this is the
        // per-stream charge.
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_streams(i, o)?;
        for (reserved, p) in self.parents.iter().enumerate() {
            if p.add_stream_for_child(dir).is_err() {
                for p in &self.parents[..reserved] {
                    p.remove_stream_for_child(dir);
                }
                self.own
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_streams(i, o);
                return Err("blocked stream from constraining edge".into());
            }
        }
        Ok(())
    }

    /// For a stream scope, give back the charge to this scope and every
    /// enclosing edge.
    ///
    /// The whole `stat` of the scope is released, and a stream scope only ever
    /// counted one stream, so the call is `remove_streams` with this scope's
    /// own direction. `add_stream`'s rollback path above only unwinds the
    /// parents it had already charged; this is the normal-exit counterpart.
    pub(super) fn remove_stream(&self, dir: Direction) {
        let (i, o) = stream_inc(dir);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_streams(i, o);
        for p in &self.parents {
            p.remove_stream_for_child(dir);
        }
    }

    fn add_stream_for_child(&self, dir: Direction) -> Result<(), String> {
        let (i, o) = stream_inc(dir);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_streams(i, o)
    }

    fn remove_stream_for_child(&self, dir: Direction) {
        let (i, o) = stream_inc(dir);
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_streams(i, o);
    }

    pub(super) fn reserve_memory(&self, size: i64, prio: u8) -> Result<(), String> {
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve_memory(size, prio)?;
        for (reserved, p) in self.parents.iter().enumerate() {
            if p.reserve_memory_for_child(size, prio).is_err() {
                for p in &self.parents[..reserved] {
                    p.release_memory_for_child(size);
                }
                self.own
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .release_memory(size);
                return Err("blocked memory reservation from constraining edge".into());
            }
        }
        Ok(())
    }

    fn reserve_memory_for_child(&self, size: i64, prio: u8) -> Result<(), String> {
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve_memory(size, prio)
    }

    pub(super) fn release_memory(&self, size: i64) {
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release_memory(size);
        for p in &self.parents {
            p.release_memory_for_child(size);
        }
    }

    fn release_memory_for_child(&self, size: i64) {
        self.own
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release_memory(size);
    }

    pub(super) fn stat(&self) -> ScopeStat {
        self.own.lock().unwrap_or_else(|e| e.into_inner()).stat
    }
}

pub(super) fn conn_inc(dir: Direction, usefd: bool) -> (usize, usize, usize) {
    match (dir, usefd) {
        (Direction::Inbound, true) => (1, 0, 1),
        (Direction::Inbound, false) => (1, 0, 0),
        (Direction::Outbound, true) => (0, 1, 1),
        (Direction::Outbound, false) => (0, 1, 0),
    }
}

pub(super) fn stream_inc(dir: Direction) -> (usize, usize) {
    match dir {
        Direction::Inbound => (1, 0),
        Direction::Outbound => (0, 1),
    }
}
