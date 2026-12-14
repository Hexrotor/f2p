//! The NAT task: owns [`super::NatManager`] and keeps it in step with the
//! swarm.
//!
//! The actor loop stays synchronous with respect to the swarm; this task holds
//! every `await` the mapping work needs (gateway discovery, SOAP, UDP), so a
//! slow router can never stall swarming.
//!
//! One ordering detail matters: the manager subscribes to listen-address
//! changes only **after** discovery succeeds, "to avoid missing some notifs
//! before the NAT has been found". Here the actor starts forwarding
//! `NewListenAddr` events immediately, so the task buffers the latest set
//! while discovery runs and performs the first sync on the newest one as soon
//! as it has a device.

use std::sync::Arc;

use libp2p::Multiaddr;
use tokio::sync::{Mutex, mpsc};

use super::NatManager;

/// What the actor tells the task.
#[derive(Debug)]
pub(crate) enum NatInput {
    /// The listen set changed. The sync always reads the whole set, so the
    /// current set is what crosses the boundary.
    Sync(Vec<Multiaddr>),
}

/// The mapping table the task publishes, readable synchronously by the actor.
///
/// The get-mapping computation runs under a lock on every `Addrs()` call; a
/// plain mutex over a small vector is that same object, and it lets the actor
/// read it without an await.
pub(crate) type SharedMappings = std::sync::Arc<std::sync::Mutex<Vec<(Multiaddr, Multiaddr)>>>;

/// What the actor holds: the task's input channel plus the mapping table.
#[derive(Clone)]
pub(crate) struct NatChannel {
    pub(crate) tx: mpsc::Sender<NatInput>,
    pub(crate) shared: SharedMappings,
}

/// Start the discovery and sync task. Returns the actor-side handle.
pub(crate) fn spawn(
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> (NatChannel, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(16);
    let shared: SharedMappings = Arc::new(std::sync::Mutex::new(Vec::new()));
    let task_shared = shared.clone();
    let handle = tokio::spawn(run(rx, task_shared, shutdown));
    (NatChannel { tx, shared }, handle)
}

async fn run(
    mut rx: mpsc::Receiver<NatInput>,
    shared: SharedMappings,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    // The listen set the actor has reported so far. Kept across discovery so
    // the first sync runs on the newest set instead of an empty one.
    let mut latest: Vec<Multiaddr> = Vec::new();
    let manager = loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
            input = rx.recv() => match input {
                None => return,
                Some(NatInput::Sync(listen)) => latest = listen,
            },
            discovered = NatManager::discover() => break discovered,
        }
    };
    let Some(manager) = manager else {
        // Discovery failed and the task stops. The host then behaves as if
        // port mapping were never set, which is what `shared` staying empty
        // means.
        loop {
            tokio::select! {
                _ = shutdown.changed() => if *shutdown.borrow() { return },
                input = rx.recv() => if input.is_none() { return },
            }
        }
    };
    let manager = Arc::new(Mutex::new(manager));

    // The first sync, on the newest set the actor has reported.
    {
        let mut mgr = manager.lock().await;
        mgr.sync(&latest).await;
        publish(&mgr, &latest, &shared).await;
    }

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    manager.lock().await.close().await;
                    return;
                }
            }
            input = rx.recv() => match input {
                None => {
                    manager.lock().await.close().await;
                    return;
                }
                Some(NatInput::Sync(listen)) => {
                    let mut mgr = manager.lock().await;
                    mgr.sync(&listen).await;
                    publish(&mgr, &listen, &shared).await;
                }
            }
        }
    }
}

/// Recompute the mapping table and store it for the actor to read.
async fn publish(manager: &NatManager, listen: &[Multiaddr], shared: &SharedMappings) {
    let mut table = Vec::new();
    for a in listen {
        if let Some(ext) = manager.get_mapping(a).await {
            table.push((a.clone(), ext));
        }
    }
    *shared.lock().unwrap_or_else(|e| e.into_inner()) = table;
}
