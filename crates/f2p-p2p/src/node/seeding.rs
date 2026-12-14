//! The routing-table seeding state machine, split out of [`super`] because the
//! actor cannot await a dial.
//!
//! Seeding runs with the configured bootstrap order (bootstrap first by
//! default):
//!
//! * the bootstrap phase dials the bootstrap peers serially in random order and
//!   reports success once `want = min(MAX_N_BOOTSTRAPPERS, len(peers))` of them
//!   connected;
//! * only when that reports false does the saved sweep dial the snapshot's
//!   peers, and only the sweep takes the refresh hold.
//!
//! The actor cannot await a dial, so the swarm's dial events advance the
//! bootstrap queue and the 50 ms tick drives the saved sweep's timeouts.

use libp2p::PeerId;

/// The number of bootstrap peers a seeding run must connect before it stops
/// dialling.
pub(crate) const MAX_N_BOOTSTRAPPERS: usize = 2;

/// The seeding state machine a synchronous actor can drive.
pub(crate) struct Seeding {
    /// Which list is being drained. Bootstrap-first order reaches `Saved` only
    /// after the bootstrap phase reported false.
    pub(crate) phase: SeedPhase,
    /// A seeding run is in progress. The fix-low-peers loop does not start a
    /// second run while one is active.
    pub(crate) active: bool,
    /// Bootstrap phase: peers still to try, in random order.
    pub(crate) queue: Vec<PeerId>,
    /// `want = min(MAX_N_BOOTSTRAPPERS, len(peers))`.
    pub(crate) want: usize,
    /// `found`, local to the bootstrap phase: bootstrap-phase successes only,
    /// never carried into the saved sweep.
    pub(crate) found: usize,
    /// The peer whose serial bootstrap dial is outstanding, so its event can
    /// advance the queue.
    pub(crate) in_flight: Option<(PeerId, libp2p::swarm::ConnectionId)>,
    /// The saved-peer sweep: every saved peer dialled through 16 slots, with
    /// the refresh hold released at the end or after `SEED_FALLBACK_DELAY`,
    /// whichever comes first.
    pub(crate) saved: SavedSweep,
    /// The refresh pass waits until the sweep releases.
    pub(crate) refresh_held: bool,
    /// The refresh tick arrived while the hold was taken: run it once the hold
    /// is released.
    pub(crate) refresh_deferred: bool,
}

/// The saved-peer sweep.
pub(crate) struct SavedSweep {
    /// Peers not yet dialled, shuffled by the saved-seed loader, each with the
    /// addresses the snapshot recorded. The sweep dials exactly those, not
    /// whatever the peerstore happens to hold at restore time.
    pub(crate) pending: Vec<crate::peer_info::PeerInfo>,
    /// Dials in flight, keyed by connection. One dial per peer, under
    /// `SEED_DIAL_TIMEOUT`.
    pub(crate) in_flight: std::collections::HashMap<libp2p::swarm::ConnectionId, SavedDial>,
    /// Saved peers that connected. Under bootstrap-first order it only feeds
    /// the give-up rule, since the fallback branch needs a non-nil fallback.
    pub(crate) answered: usize,
    /// Number of dials finished.
    pub(crate) completed: usize,
    /// When the sweep started.
    pub(crate) started: Option<tokio::time::Instant>,
    /// Set when the node looks offline, cancelling the sweep.
    pub(crate) cancelled: bool,
    /// Every dial finished.
    pub(crate) done: bool,
    /// The refresh hold was released.
    pub(crate) hold_released: bool,
}

pub(crate) struct SavedDial {
    pub(crate) peer: PeerId,
    pub(crate) started: tokio::time::Instant,
    /// The 2 s soft timeout already freed this dial's slot.
    pub(crate) slot_released: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeedPhase {
    /// The bootstrap peers are dialled serially.
    Bootstrap,
    /// The saved peers are swept.
    Saved,
}

impl Seeding {
    pub(crate) fn new() -> Self {
        Self {
            phase: SeedPhase::Bootstrap,
            active: false,
            queue: Vec::new(),
            want: 0,
            found: 0,
            in_flight: None,
            saved: SavedSweep {
                pending: Vec::new(),
                in_flight: std::collections::HashMap::new(),
                answered: 0,
                completed: 0,
                started: None,
                cancelled: false,
                done: false,
                hold_released: false,
            },
            refresh_held: false,
            refresh_deferred: false,
        }
    }

    /// The bootstrap phase's success counter: `found++`, and at
    /// `found == want` the phase returns true — which in the default order
    /// means the saved sweep is skipped.
    ///
    /// Returns whether that threshold was reached.
    pub(crate) fn bootstrap_connected(&mut self) -> bool {
        self.found += 1;
        if self.found == self.want {
            self.queue.clear();
            self.active = false;
            true
        } else {
            false
        }
    }
}
