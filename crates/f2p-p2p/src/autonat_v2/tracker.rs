//! The address-reachability tracker: the loop that decides when to probe and
//! folds the probe results into reachable/unreachable/unknown sets.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use libp2p::Multiaddr;
use tokio::{sync::oneshot, time::Instant};

use crate::autonat_v2::{
    AutoNat, AutoNatError,
    probe::{MAX_TRACKED_ADDRS, ProbeManager},
};

/// Default interval between reachability refresh passes.
pub(crate) const DEFAULT_REACHABILITY_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Maximum backoff interval after persistent probe errors.
pub(crate) const MAX_BACKOFF_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Initial backoff interval.
pub(crate) const BACKOFF_START_INTERVAL: Duration = Duration::from_secs(5);
/// Deadline for one probe.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Consecutive errors before a probe run backs off.
pub(crate) const MAX_CONSECUTIVE_ERRORS: i64 = 20;
/// Number of probe workers.
pub(crate) const DEFAULT_MAX_CONCURRENCY: usize = 5;
/// Delay before probing after the address set changes.
pub(crate) const NEW_ADDRS_PROBE_DELAY: Duration = Duration::from_secs(1);
/// Deadline for one full refresh pass.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The confirmed sets, shared with the actor: reachable, unreachable and
/// unknown addresses.
pub(crate) type SharedConfirmed = Arc<Mutex<(Vec<Multiaddr>, Vec<Multiaddr>, Vec<Multiaddr>)>>;

/// The actor-side handle to a running tracker.
pub(crate) struct TrackerHandle {
    new_addrs: tokio::sync::watch::Sender<Vec<Multiaddr>>,
    /// Close signal, then join. The confirmed sets live in the actor's own
    /// `SharedConfirmed` slot, so they are not duplicated here.
    cancel: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    join: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TrackerHandle {
    /// Hand the current listen set to the tracker.
    ///
    /// The addrs-manager side blocks on a capacity-1 channel. The caller here
    /// is the actor's event loop, which must not block, so the value goes
    /// through a `watch`: `send_replace` is synchronous and keeps the newest
    /// value. An intermediate set may be skipped, which is harmless because
    /// `probe_manager::update_addrs` is idempotent — it keeps the surviving
    /// statuses and recomputes the primaries from scratch.
    pub(crate) fn update_addrs(&self, addrs: Vec<Multiaddr>) {
        self.new_addrs.send_replace(addrs);
    }

    /// Signal the loop and wait for it. Called from `Node::close`.
    pub(crate) async fn close(&self) {
        if let Some(tx) = self.cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        let join = self.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(join) = join {
            let _ = join.await;
        }
    }
}

impl Drop for TrackerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self
            .cancel
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
    }
}

/// Start the tracker. `confirmed` is the slot the actor already holds; `None`
/// builds a private one, which is what happens when AutoNATv2 runs without the
/// actor (the standalone tests).
pub(crate) fn spawn(
    node: crate::Node,
    autonat: Arc<AutoNat>,
    confirmed: Option<SharedConfirmed>,
    timing: crate::AutoNatV2Timing,
) -> TrackerHandle {
    let (new_tx, new_rx) = tokio::sync::watch::channel(Vec::<Multiaddr>::new());
    let confirmed = confirmed.unwrap_or_else(crate::autonat_v2::new_confirmed_slot);
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
    let shared = confirmed.clone();
    let join = tokio::spawn(run(node, autonat, new_rx, shared, cancel_rx, timing));
    TrackerHandle {
        new_addrs: new_tx,
        cancel: std::sync::Mutex::new(Some(cancel_tx)),
        join: std::sync::Mutex::new(Some(join)),
    }
}

/// The tracker loop: wait for a refresh tick or a probe deadline, run a
/// refresh, and publish the confirmed sets.
async fn run(
    node: crate::Node,
    autonat: Arc<AutoNat>,
    mut new_addrs: tokio::sync::watch::Receiver<Vec<Multiaddr>>,
    confirmed: SharedConfirmed,
    mut cancel: oneshot::Receiver<()>,
    timing: crate::AutoNatV2Timing,
) {
    let pm = Arc::new(Mutex::new(ProbeManager::new(timing)));
    // The ticker fires after the interval, not immediately.
    let refresh = timing.reachability_refresh_interval;
    let mut ticker = tokio::time::interval_at(Instant::now() + refresh, refresh);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // No timer armed is `next_probe_time == None`.
    let mut next_probe_time: Option<Instant> = None;
    // The running task's cancel and completion channels.
    let mut task: Option<RunningTask> = None;
    let mut backoff_interval: Option<Duration> = None;

    // The notify half runs after every select arm.
    macro_rules! after_select {
        () => {{
            let (curr_reachable, curr_unreachable, curr_unknown) = {
                let mut pm = pm.lock().unwrap_or_else(|e| e.into_inner());
                pm.append_confirmed_addrs(Instant::now())
            };
            let changed = {
                let mut c = confirmed.lock().unwrap_or_else(|e| e.into_inner());
                let changed = *c
                    != (
                        curr_reachable.clone(),
                        curr_unreachable.clone(),
                        curr_unknown.clone(),
                    );
                *c = (curr_reachable, curr_unreachable, curr_unknown);
                changed
            };
            // The actor's next `update_addrs` reads the slot, so the change
            // is already visible and only the log remains.
            if changed {
                tracing::debug!("host reachable addrs updated");
            }
        }};
    }

    loop {
        // While `next_probe_time` is `None` the timer parks far in the
        // future; `sleep_until` is re-created every iteration from the same
        // absolute instant, so no branch loses the timer.
        let due = next_probe_time
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600 * 24 * 365));
        tokio::select! {
            _ = &mut cancel => {
                // Shutdown: cancel the running task and drain it.
                if let Some(mut t) = task.take() {
                    t.cancel();
                    let _ = t.wait_backoff().await;
                }
                return;
            }
            _ = ticker.tick() => {
                // Start a refresh only when no task is running and no probe
                // is scheduled.
                if task.is_none() && next_probe_time.is_none() {
                    task = start_refresh(node.clone(), autonat.clone(), pm.clone());
                }
            }
            _ = tokio::time::sleep_until(due) => {
                // The scheduled probe is due.
                if task.is_none() {
                    task = start_refresh(node.clone(), autonat.clone(), pm.clone());
                }
                next_probe_time = None;
            }
            backoff = async {
                match task.as_mut() {
                    Some(t) => t.wait_backoff().await,
                    // No task: wait forever, exactly like an unarmed backoff
                    // channel.
                    None => std::future::pending().await,
                }
            } => {
                task = None;
                // On completion start the next probe immediately, or wait
                // for backoff.
                let wait = if backoff {
                    let next = new_backoff_interval(backoff_interval);
                    backoff_interval = Some(next);
                    next
                } else {
                    // Clearing the interval makes the next backoff restart at
                    // `BACKOFF_START_INTERVAL`.
                    backoff_interval = None;
                    Duration::ZERO
                };
                next_probe_time = Some(Instant::now() + wait);
            }
            addrs = new_addrs.changed() => {
                // A closed sender cannot happen while the handle is alive;
                // treat it as "no more updates" and park on the other arms.
                let Ok(()) = addrs else { continue };
                let addrs = new_addrs.borrow_and_update().clone();
                if let Some(mut t) = task.take() {
                    t.cancel();
                    let _ = t.wait_backoff().await;
                }
                update_tracked_addrs(&pm, addrs);
                let new_addrs_next_time = Instant::now() + NEW_ADDRS_PROBE_DELAY;
                if next_probe_time.is_none_or(|t| t < new_addrs_next_time) {
                    next_probe_time = Some(new_addrs_next_time);
                }
            }
        }
        after_select!();
    }
}

struct RunningTask {
    /// Cancelling makes the workers stop at their next check and abort an
    /// in-flight request.
    cancel: Option<tokio::sync::watch::Sender<bool>>,
    /// Delivers once, when the task's worker group is done.
    backoff_rx: Option<oneshot::Receiver<bool>>,
}

impl RunningTask {
    fn cancel(&mut self) {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(true);
        }
    }

    /// Wait for the task's completion signal. After this returns the receiver
    /// is consumed, so a second call blocks forever like an unarmed channel.
    ///
    /// The receiver stays in place until it actually resolves: a `select!`
    /// arm that loses the race must not take it, or the task's completion
    /// signal — and with it the `addrs changed` branch's cancel-and-drain —
    /// would wait forever.
    async fn wait_backoff(&mut self) -> bool {
        let Some(rx) = self.backoff_rx.as_mut() else {
            return std::future::pending().await;
        };
        let v = rx.await.unwrap_or_default();
        self.backoff_rx = None;
        v
    }
}

/// `current <= 0` (or no previous interval) restarts at
/// `BACKOFF_START_INTERVAL`; otherwise it doubles, capped at
/// `MAX_BACKOFF_INTERVAL`.
fn new_backoff_interval(current: Option<Duration>) -> Duration {
    let Some(current) = current else {
        return BACKOFF_START_INTERVAL;
    };
    let doubled = current.saturating_mul(2);
    if doubled > MAX_BACKOFF_INTERVAL {
        return MAX_BACKOFF_INTERVAL;
    }
    doubled
}

/// Only public addresses are tracked, capped at `MAX_TRACKED_ADDRS`.
fn update_tracked_addrs(pm: &Arc<Mutex<ProbeManager>>, mut addrs: Vec<Multiaddr>) {
    addrs.retain(libp2p::autonat::v1::service::is_public_addr);
    if addrs.len() > MAX_TRACKED_ADDRS {
        tracing::error!(
            total = addrs.len(),
            max = MAX_TRACKED_ADDRS,
            dropping = addrs.len() - MAX_TRACKED_ADDRS,
            "too many addresses for addrs reachability tracker; dropping some"
        );
        addrs.truncate(MAX_TRACKED_ADDRS);
    }
    pm.lock()
        .unwrap_or_else(|e| e.into_inner())
        .update_addrs(addrs);
}

/// Up to `DEFAULT_MAX_CONCURRENCY` workers drain `get_probe` until it comes
/// back empty, the refresh deadline ends, or the errors look persistent.
///
/// `None` means no probe to run: the channel never fires and the caller keeps
/// waiting.
fn start_refresh(
    node: crate::Node,
    autonat: Arc<AutoNat>,
    pm: Arc<Mutex<ProbeManager>>,
) -> Option<RunningTask> {
    {
        let mut p = pm.lock().unwrap_or_else(|e| e.into_inner());
        if p.get_probe(Instant::now()).is_empty() {
            return None;
        }
    }
    let (backoff_tx, backoff_rx) = oneshot::channel::<bool>();
    // The watch stands in for the cancel half of the refresh context, so an
    // in-flight probe can be cut.
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let mut backoff = false;
        let deadline = Instant::now() + REFRESH_TIMEOUT;
        let consecutive_errors = Arc::new(Mutex::new(0i64));
        let mut workers = Vec::new();
        for _ in 0..DEFAULT_MAX_CONCURRENCY {
            let node = node.clone();
            let autonat = autonat.clone();
            let pm = pm.clone();
            let errors = consecutive_errors.clone();
            let mut cancel = cancel_rx.clone();
            workers.push(tokio::spawn(async move {
                loop {
                    // Stop at the deadline or on cancellation.
                    if Instant::now() >= deadline || *cancel.borrow() {
                        return false;
                    }
                    let reqs = {
                        let mut p = pm.lock().unwrap_or_else(|e| e.into_inner());
                        let reqs = p.get_probe(Instant::now());
                        if reqs.is_empty() {
                            return false;
                        }
                        p.mark_probe_in_progress(&reqs);
                        reqs
                    };
                    let probe_deadline = (Instant::now() + PROBE_TIMEOUT).min(deadline);
                    let probe = autonat.get_reachability(&node, reqs.clone());
                    let res = tokio::select! {
                        biased;
                        // Cancellation reaches the client as `Canceled`.
                        _ = cancel.changed() => {
                            pm.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .complete_probe(&reqs, &Err(AutoNatError::Canceled), Instant::now());
                            return false;
                        }
                        r = tokio::time::timeout_at(probe_deadline, probe) => match r {
                            Ok(r) => r,
                            // A probe timeout is a client error, which the
                            // counting path treats as an error.
                            Err(_) => Err(AutoNatError::Client("probe timeout".into())),
                        },
                    };
                    // Every non-cancel error counts, success resets, and past
                    // `MAX_CONSECUTIVE_ERRORS` the error becomes persistent.
                    let persistent = {
                        let mut n = errors.lock().unwrap_or_else(|e| e.into_inner());
                        match &res {
                            Err(AutoNatError::Canceled) => {
                                *n = 0;
                                false
                            }
                            Err(e) => {
                                *n += 1;
                                is_error_persistent(e) || *n > MAX_CONSECUTIVE_ERRORS
                            }
                            Ok(_) => {
                                *n = 0;
                                false
                            }
                        }
                    };
                    pm.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .complete_probe(&reqs, &res, Instant::now());
                    if persistent {
                        return true;
                    }
                }
            }));
        }
        for w in workers {
            backoff |= w.await.unwrap_or(false);
        }
        let _ = backoff_tx.send(backoff);
    });
    Some(RunningTask {
        cancel: Some(cancel_tx),
        backoff_rx: Some(backoff_rx),
    })
}

/// Whether the error is persistent on its own.
fn is_error_persistent(err: &AutoNatError) -> bool {
    matches!(err, AutoNatError::PrivateAddrs | AutoNatError::NoPeers)
}
