//! The owning actor task: holds the `Swarm` and serves [`Command`]s.
//!
//! A function-style API lets the caller talk to the host directly; here the
//! `Swarm` must be polled by a single task instead. This module owns that task.
//! Everything else in the crate is a thin async node over it.
//!
//! The actor is split by the kind of work it does:
//! - this file — the [`State`] it carries and the `select!` loop that drives it;
//! - [`commands`] — the `Command` arm, i.e. the calls the caller makes;
//! - [`events`] — the `SwarmEvent` arm, i.e. what the network reports;
//! - [`timers`] — the deadline pass that runs on every tick.

mod commands;
mod conns;
mod event_helpers;
mod events;
mod seeding;
mod state;
mod timers;

pub(crate) use commands::{current_local_addrs, refresh_advertised_addrs};
pub(crate) use conns::{
    Connectedness, connected_addrs, connectedness, is_any_relayed, is_fully_connected, strip_p2p,
};
#[cfg(test)]
pub(crate) use event_helpers::lookup_check_passed;
pub(crate) use event_helpers::{record_peer_addr, record_peer_addr_with_ttl, sync_tracker_addrs};
pub(crate) use seeding::{MAX_N_BOOTSTRAPPERS, SavedDial, SeedPhase, Seeding};
#[cfg(test)]
pub(crate) use state::RelayLimit;
pub(crate) use state::{AddrEntry, ConnRecord, State};

use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt;
use libp2p::{Multiaddr, PeerId, Swarm, kad::QueryId};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::{
    autorelay::{self, AutoRelay},
    behaviour::Behaviour,
    command::{Command, LookupOutcome},
    connmgr::{self, ConnLimits},
    dht::{self, bootstrap, refresh},
    error::Error,
};

use commands::handle_command;
use events::handle_event;
use timers::expire_pending;

pub(crate) type QueryMap = HashMap<QueryId, PendingQuery>;
/// Pending `connect()` replies keyed by dial attempt. Both success and
/// failure events carry `DialOpts::connection_id()`, so a late error cannot
/// consume the reply sender for a newer dial to the same peer.
pub(crate) type DialMap = HashMap<libp2p::swarm::ConnectionId, PendingDial>;

pub(crate) struct PendingDial {
    pub(crate) peer: PeerId,
    pub(crate) reply: oneshot::Sender<Result<(), Error>>,
    /// Additional callers waiting on the **same** dial.
    ///
    /// Concurrent dials to one peer are coalesced: the first creates the dial,
    /// every later caller waits on the same result channel. `DialOpts`
    /// otherwise defaults to `PeerCondition::Disconnected | NotDialing` and
    /// **rejects** the second attempt with
    /// `DialError::DialPeerConditionFalse`. Without this, a follow-up dial
    /// during an in-flight attempt fails instantly and leaves the peer
    /// unconnected, so a lookup that already found the peer is reported as
    /// not-found.
    pub(crate) waiters: Vec<oneshot::Sender<Result<(), Error>>>,
}

pub(crate) enum PendingQuery {
    ClosestPeers {
        reply: oneshot::Sender<Result<LookupOutcome, Error>>,
        /// The lookup key, kept so a completed lookup can reset the refresh
        /// timer of the CPL bucket it touched.
        key: Vec<u8>,
        deadline: tokio::time::Instant,
        /// Set once the deadline fired: the query was asked to finish so its
        /// partial peer set can be reported. If no final event arrives before
        /// this second deadline, the query is abandoned with `Error::Timeout`.
        forced_finish_at: Option<tokio::time::Instant>,
        /// Whether the lookup ended because the caller's deadline expired.
        ///
        /// Such a lookup is reported as un-completed: `find_peer` still scans
        /// the partial set, but `GetClosestPeers` returns the timeout and skips
        /// the CPL reset. A forced `finish()` emits kad's
        /// *finished* event, which by itself looks identical to a normal
        /// completion, so the distinction is kept here.
        deadline_hit: bool,
        /// The lookup ends as soon as this peer is connected.
        stop_peer: Option<PeerId>,
        /// Whether `expire_pending` already acted on `stop_peer`, so the check
        /// runs once instead of on every tick.
        pinned: bool,
        /// Whether this lookup's CPL bucket is reset on completion: true for
        /// `GetClosestPeers`, false for `find_peer`.
        reset_cpl: bool,
    },
}

/// The two maintenance clocks, passed in by the builder.
pub(crate) struct Maintenance {
    pub fix_low_peers: Duration,
    /// Extension: cap the per-refresh CPL walk at `0..=N`, `0` = no cap.
    pub refresh_cpl_limit: usize,
    pub refresh: Duration,
    /// `None` keeps static reachability: the node never re-evaluates its
    /// DHT mode or starts AutoRelay. `Some` is the automatic mode path a node
    /// takes when the caller supplies a peer source for AutoRelay.
    pub autorelay: Option<autorelay::Config>,
    /// DHT server mode is pinned: reachability events must not flip the DHT
    /// back to client mode.
    pub server_mode_auto: bool,
    /// How many `peer_found` probes may run at once. Defaults to 256.
    pub lookup_check_concurrency: usize,
    /// How many liveness checks the refresh sweep may run at once. `0` means
    /// "no limit", matching an unbounded refresh manager; the default is also
    /// 0.
    pub routing_table_check_concurrency: usize,
    /// How long a routing-table peer may go without answering before its
    /// liveness is checked in the next refresh cycle.
    pub liveness_threshold: Duration,
    /// The lookup concurrency (α). The restore threshold is
    /// `max(alpha, MAX_N_BOOTSTRAPPERS)`.
    pub alpha: usize,
    /// The AutoNAT service's enable/disable channel. `None` when the NAT
    /// service option was not set.
    pub nat_enabled: Option<tokio::sync::mpsc::Sender<bool>>,
    /// The NAT port-mapping task's channel and the mapping table it publishes.
    /// `None` when the option was not set.
    pub nat: Option<crate::nat::task::NatChannel>,
    /// The AutoNAT server set, `None` without AutoNATv2 enabled.
    pub autonat_v2: Option<std::sync::Arc<crate::autonat_v2::AutoNat>>,
    /// The address-manager inputs this crate has: the confirmed-address slot
    /// and the operator's address factory output.
    pub confirmed: Option<crate::autonat_v2::SharedConfirmed>,
    /// The operator's addresses, i.e. the `AddrsFactory` output.
    pub external_addrs: Vec<Multiaddr>,
    /// The operator's `AddrsFactory`, applied to the dialable set before it is
    /// advertised.
    pub addrs_factory: Option<crate::builder::AddrsFactory>,
    /// The tracker handle, shared with [`State`] so the actor can feed it the
    /// listen set. `None` without AutoNATv2.
    pub tracker:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::autonat_v2::TrackerHandle>>>>,
}

pub(crate) fn spawn(
    swarm: Swarm<Behaviour>,
    rx: mpsc::Receiver<Command>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    conn_limits: Option<ConnLimits>,
    maintenance: Maintenance,
) -> JoinHandle<()> {
    tokio::spawn(run(swarm, rx, shutdown, conn_limits, maintenance))
}

async fn run(
    mut swarm: Swarm<Behaviour>,
    mut rx: mpsc::Receiver<Command>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    conn_limits: Option<ConnLimits>,
    mut maintenance: Maintenance,
) {
    let mut state = State {
        pending_queries: HashMap::new(),
        pending_dials: HashMap::new(),
        peer_dial_waiters: HashMap::new(),
        pending_self_refresh: HashMap::new(),
        peerstore: HashMap::new(),
        tagged: HashMap::new(),
        protected: HashMap::new(),
        connected_since: HashMap::new(),
        peer_conns: HashMap::new(),
        stream_counts: swarm.behaviour().stream.stream_counts(),
        conns: HashMap::new(),
        pending_relay_limits: HashMap::new(),
        cpl_refreshed_at: HashMap::new(),
        cpl_refresh_pending: false,
        refresh_requested: false,
        refresh_requested_forced: false,
        refresh_waiters: Vec::new(),
        pass_waiters: Vec::new(),
        cpl_refresh_in_flight: None,
        cpl_refresh_self: None,
        cpl_pass_started: false,
        cpl_pass_snapshot: false,
        cpl_self_started: false,
        cpl_pass_timestamps: Vec::new(),
        cpl_refresh_deadline: None,
        cpl_refresh_cursor: 0,
        cpl_refresh_max: 0,
        refresh_cpl_limit: maintenance.refresh_cpl_limit,
        cpl_refresh_extension: None,
        cpl_refresh_forced: false,
        local_key_hashed: refresh::sha256(&swarm.local_peer_id().to_bytes()),
        seeds: std::collections::HashSet::new(),
        seeding: Seeding::new(),
        rt_snapshot: None,
        dht_alpha: maintenance.alpha,
        fix_low_peers_pending: false,
        refresh_tick_queued: false,
        rt_freeze_at: None,
        rt_freeze_epoch: 0,
        dht_peers: std::collections::HashSet::new(),
        lookup_checks: dht::LookupCheckState::new(maintenance.lookup_check_concurrency),
        last_query_at: HashMap::new(),
        liveness_checks: HashMap::new(),
        dial_backoff: crate::backoff::DialBackoff::default(),
        dial_addrs: HashMap::new(),
        nat_enabled: maintenance.nat_enabled,
        nat: maintenance.nat,
        autonat_v2: maintenance.autonat_v2.clone(),
        autonat_servers: std::collections::HashSet::new(),
        confirmed: maintenance.confirmed.clone(),
        host_reachability: crate::autonat_v2::Reachability::Unknown,
        external_addrs: maintenance.external_addrs.clone(),
        addrs_factory: maintenance.addrs_factory.take(),
        local_addrs_last: Vec::new(),
        tracker: maintenance.tracker.clone(),
        autorelay: maintenance
            .autorelay
            .as_ref()
            .map(|c| AutoRelay::new(c.clone(), tokio::time::Instant::now())),
        dht_auto: maintenance.server_mode_auto,
    };
    // Install the factory output before serving: a connection established
    // before the first address event must already see the factory set, not the
    // raw listener set. Listen events refresh this again as soon as they are
    // processed.
    refresh_advertised_addrs(&mut swarm, &state);
    // Silence period gate: when the last trim started.
    let mut last_trim: Option<tokio::time::Instant> = None;
    // A lookup's stop condition is evaluated on every event, which is
    // immediate. The actor instead polls on a tick, so the tick that notices
    // "target connected" is pure added latency on the critical path of every
    // cold `find_peer`. 50 ms keeps that cost negligible while still being
    // cheap.
    let mut ticker = tokio::time::interval(Duration::from_millis(50));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // The two maintenance clocks, both independent of any caller action.
    let mut fix_low_peers_timer = tokio::time::interval(maintenance.fix_low_peers);
    fix_low_peers_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut refresh_timer = tokio::time::interval(maintenance.refresh);
    refresh_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first `interval` tick fires immediately; `fix_low_peers` does run
    // once at startup, so keep that one and skip only the refresh, whose first
    // run the caller triggers through `Node::bootstrap()`.
    refresh_timer.tick().await;

    // Routing-table persistence: the first save comes after
    // `min(refreshInterval, PersistInterval)`, then one every `PersistInterval`
    // (an hour by default).
    let mut persist_timer = tokio::time::interval_at(
        tokio::time::Instant::now() + dht::persistence::first_save_delay(maintenance.refresh),
        dht::persistence::PERSIST_INTERVAL,
    );
    persist_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Backoff cleanup: every `BACKOFF_MAX` it drops entries whose addresses
    // have all expired.
    let mut backoff_timer = tokio::time::interval(crate::backoff::BACKOFF_MAX);
    backoff_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    backoff_timer.tick().await;

    // The AutoNAT throttle sweep: every ten minutes, drop the throttle entries
    // whose deadline passed.
    let mut autonat_throttle_timer = tokio::time::interval(Duration::from_secs(10 * 60));
    autonat_throttle_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    autonat_throttle_timer.tick().await;

    // The address manager's background ticker recomputes the host address set
    // and re-feeds the tracker, independent of any listener event. The listen
    // events are separate triggers of the same recomputation; the ticker is
    // what catches everything else — a DHCP or interface change that alters
    // local interface resolution with no listener moving.
    let mut addrs_timer =
        tokio::time::interval(crate::autonat_v2::addrs_manager::ADDR_CHANGE_TICKR_INTERVAL);
    addrs_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    addrs_timer.tick().await;

    // The resource manager's background ticker: a one-minute ticker that gc's
    // the peer scope map. Without it every peer ever seen keeps a scope for
    // the process lifetime.
    let mut rcmgr_gc_timer = tokio::time::interval(Duration::from_secs(60));
    rcmgr_gc_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    rcmgr_gc_timer.tick().await;

    // At startup the refresh manager force-refreshes every CPL bucket allowed
    // by `refresh_cpl_limit` regardless of `cpl_refreshed_at`. On a fresh node
    // that is what fills the far buckets before the first external lookup ever
    // arrives.
    state.cpl_refresh_pending = true;
    state.cpl_refresh_forced = true;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(c) => if !handle_command(&mut swarm, c, &mut state) {
                        break;
                    },
                    None => break,
                }
            }
            event = swarm.select_next_some() => {
                handle_event(&mut swarm, event, &mut state);
            }
            _ = ticker.tick() => {
                expire_pending(&mut swarm, &mut state);
                // `fix_low_peers` runs once per signal. Draining the flag here
                // coalesces signals: however many peers were admitted since the
                // last tick, this runs one pass.
                if state.fix_low_peers_pending {
                    state.fix_low_peers_pending = false;
                    // A pass also requests a refresh once the table is
                    // non-empty, and that refresh starts with the self lookup —
                    // the lookup that announces us to the nodes a FIND_PEER for
                    // us visits.
                    //
                    // `request_refresh(..., false)` is the non-forced,
                    // non-blocking variant: it queues a pass instead of waiting
                    // for one, and the pass runs the self lookup first.
                    if bootstrap::fix_low_peers(&mut swarm, &mut state) {
                        refresh::request_refresh(&mut state, false);
                    }
                }
                // Pass state, advanced one serial step per tick.
                // `cpl_refresh_pending` is cleared first and re-set below when
                // the pass is still alive; `finish_cpl_pass` may itself request
                // another pass, and clearing after it would swallow that
                // request.
                if state.cpl_refresh_pending {
                    state.cpl_refresh_pending = false;
                    if refresh::refresh_stale_cpl(
                        &mut swarm,
                        &mut state,
                        maintenance.refresh,
                        maintenance.liveness_threshold,
                        maintenance.routing_table_check_concurrency,
                    ) {
                        state.cpl_refresh_pending = true;
                    } else {
                        // The pass ended: resolve `Refresh`'s waiters.
                        for w in state.pass_waiters.drain(..) {
                            let _ = w.send(Ok(()));
                        }
                    }
                }
                // A refresh request that arrived while the pass was running:
                // its waiters are carried to the queued pass, so a blocking
                // request is never dropped. Start the queued pass once the
                // running one is done.
                if state.refresh_requested && !state.cpl_refresh_pending {
                    state.refresh_requested = false;
                    state.cpl_refresh_pending = true;
                    state.cpl_refresh_forced |= std::mem::take(&mut state.refresh_requested_forced);
                    state.pass_waiters.append(&mut state.refresh_waiters);
                }
                // Tick buffering: a tick that arrived mid-pass is replayed
                // once the pass is over.
                if state.refresh_tick_queued && !state.cpl_refresh_pending {
                    state.refresh_tick_queued = false;
                    refresh::on_refresh_tick(&mut state);
                }
                if let Some(ar) = state.autorelay.as_mut() {
                    ar.step(&mut swarm);
                }
                // The sweep has its own timers; the actor drives them from this
                // tick.
                bootstrap::on_seed_tick(&mut swarm, &mut state);
                // Trim at most once per silence period, deliberately: the tick
                // here is 50 ms, so without the gate a node above its high
                // watermark would start a trim on every tick and re-sort the
                // whole connection set 20 times a second.
                //
                // The gate is `connCount < highWater → skip`, where `connCount`
                // counts connections. A trim that finds itself below `low` then
                // does nothing.
                if let Some(limits) = conn_limits.as_ref() {
                    let due = last_trim.is_none_or(|t| t.elapsed() >= limits.silence);
                    let conn_count: usize = state.peer_conns.values().map(Vec::len).sum();
                    if due && conn_count >= limits.high {
                        connmgr::trim_connections(&mut swarm, &mut state, limits);
                        last_trim = Some(tokio::time::Instant::now());
                    }
                }
            }
            _ = fix_low_peers_timer.tick() => {
                // The fix-low-peers maintenance clock: one pass per tick.
                if bootstrap::fix_low_peers(&mut swarm, &mut state) {
                    refresh::request_refresh(&mut state, false);
                }
            }
            _ = refresh_timer.tick() => {
                // Every wakeup is handled the same: a tick, a blocking refresh
                // request or a non-blocking one all request a pass. A tick
                // arriving mid-pass is coalesced into a single replay.
                refresh::on_refresh_tick(&mut state);
            }
            _ = backoff_timer.tick() => {
                // Backoff cleanup, on its `BACKOFF_MAX` ticker.
                state.dial_backoff.cleanup();
            }
            _ = autonat_throttle_timer.tick() => {
                // The AutoNAT throttle sweep.
                if let Some(an) = state.autonat_v2.as_ref() {
                    an.prune_throttle();
                }
            }
            _ = addrs_timer.tick() => {
                // Every tick falls through to a tracker sync and an
                // advertised-address refresh.
                crate::node::sync_tracker_addrs(&swarm, &mut state);
                crate::node::refresh_advertised_addrs(&mut swarm, &state);
            }
            _ = rcmgr_gc_timer.tick() => {
                // The resource manager's peer-scope GC.
                swarm.behaviour_mut().rcmgr().gc();
            }
            _ = persist_timer.tick() => {
                // The routing-table save loop.
                let table = bootstrap::routing_table_peer_ids(&mut swarm);
                // The snapshot needs each table peer's connected addresses;
                // the actor keeps the per-connection addresses in `conns`, so
                // project them onto the table's peers here.
                let mut connected: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
                let mut live_peerstore: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
                for p in &table {
                    let addrs = state.live_peer_addrs(p);
                    live_peerstore.insert(*p, addrs.clone());
                    connected.insert(*p, connected_addrs(&state.conns, *p, &addrs));
                }
                let now = std::time::SystemTime::now();
                if let Some(s) = dht::persistence::save(
                    &table,
                    &live_peerstore,
                    &connected,
                    state.rt_snapshot.as_ref(),
                    now,
                ) {
                    state.rt_snapshot = Some(s);
                }
            }
        }
    }

    for (_, q) in state.pending_queries.drain() {
        match q {
            PendingQuery::ClosestPeers { reply, .. } => {
                let _ = reply.send(Err(Error::Closed));
            }
        }
    }
    for (_, dial) in state.pending_dials.drain() {
        let _ = dial.reply.send(Err(Error::Closed));
    }
    for (_, reply) in state.pending_self_refresh.drain() {
        let _ = reply.send(Err(Error::Closed));
    }
    for w in state.refresh_waiters.drain(..) {
        let _ = w.send(Err(Error::Closed));
    }
    for w in state.pass_waiters.drain(..) {
        let _ = w.send(Err(Error::Closed));
    }
}
