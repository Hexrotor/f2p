//! Per-(peer, address) dial backoff.
//!
//! One backoff entry is tracked per `(peer, address)` so a dead peer stops
//! consuming dial slots: whenever every address of a peer times out, those
//! addresses enter backoff. Each later dial checks every address first; an
//! address still backing off is skipped, and a dial whose addresses are all
//! skipped exits promptly without touching the network. A successful dial
//! removes the peer and all of its addresses from backoff.
//!
//! rust-libp2p's swarm has no such state (`libp2p-swarm` exposes no backoff),
//! and the node dials through `Swarm::dial`, so the bookkeeping lives here
//! and is consulted before each address dial is started.
//!
//! The delay is quadratic, not exponential:
//!
//! ```text
//! backoff = BACKOFF_BASE + BACKOFF_COEF * tries^2      (capped at BACKOFF_MAX)
//! ```
//!
//! `clear` deletes the peer's whole entry.

use std::collections::HashMap;
use std::time::Duration;

use libp2p::{Multiaddr, PeerId};

/// Base delay for a first failure: 5 seconds.
pub(crate) const BACKOFF_BASE: Duration = Duration::from_secs(5);

/// Quadratic coefficient: 1 second per `tries^2`.
pub(crate) const BACKOFF_COEF: Duration = Duration::from_secs(1);

/// Maximum backoff: 5 minutes.
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

struct Entry {
    tries: u32,
    until: tokio::time::Instant,
}

/// Backoff state: one entry per peer and address.
#[derive(Default)]
pub(crate) struct DialBackoff {
    entries: HashMap<PeerId, HashMap<Multiaddr, Entry>>,
}

impl DialBackoff {
    /// Whether the dial to `addr` must be skipped.
    pub(crate) fn backoff(&self, peer: PeerId, addr: &Multiaddr) -> bool {
        let now = tokio::time::Instant::now();
        self.entries
            .get(&peer)
            .and_then(|m| m.get(addr))
            .is_some_and(|e| now < e.until)
    }

    /// A first failure waits `BACKOFF_BASE`; each later one waits
    /// `BACKOFF_BASE + BACKOFF_COEF*tries^2`, capped at `BACKOFF_MAX`.
    pub(crate) fn add_backoff(&mut self, peer: PeerId, addr: Multiaddr) {
        let now = tokio::time::Instant::now();
        let map = self.entries.entry(peer).or_default();
        match map.get_mut(&addr) {
            None => {
                map.insert(
                    addr,
                    Entry {
                        tries: 1,
                        until: now + BACKOFF_BASE,
                    },
                );
            }
            Some(e) => {
                e.until = now + backoff_time(e.tries);
                e.tries = e.tries.saturating_add(1);
            }
        }
    }

    /// Drop every backoff entry for the peer, on every address.
    pub(crate) fn clear(&mut self, peer: PeerId) {
        self.entries.remove(&peer);
    }

    /// Run on the `BACKOFF_MAX` ticker: a peer whose every address has
    /// expired longer than its own backoff window loses its entry entirely.
    pub(crate) fn cleanup(&mut self) {
        let now = tokio::time::Instant::now();
        self.entries
            .retain(|_, map| map.values().any(|e| now < e.until + backoff_time(e.tries)));
    }
}

/// `min(BACKOFF_BASE + BACKOFF_COEF*tries^2, BACKOFF_MAX)`.
pub(crate) fn backoff_time(tries: u32) -> Duration {
    let t = u64::from(tries);
    let scaled = BACKOFF_BASE + BACKOFF_COEF * u32::try_from(t * t).unwrap_or(u32::MAX);
    scaled.min(BACKOFF_MAX)
}
