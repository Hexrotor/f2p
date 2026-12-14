//! Node-scoped transport byte counters.
//!
//! The yamux and QUIC muxers are created outside the swarm, so peer and
//! protocol are not known at the point where bytes are counted. This crate
//! therefore reports **totals per node** only: every byte read from or written
//! to each muxer's socket, including yamux keep-alive PINGs and QUIC's UDP
//! payload. The two transports count different layers (TCP payload vs UDP
//! payload with QUIC headers), so the totals are for diagnostics and trends,
//! not an IP-wire measurement.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// All data sent and received by this node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BandwidthTotals {
    pub tx_bytes: u64,
    pub rx_bytes: u64,
}

#[derive(Debug, Default)]
pub(crate) struct TrafficCounters {
    tx: AtomicU64,
    rx: AtomicU64,
}

impl TrafficCounters {
    /// A sink shared by the yamux and QUIC transports of one node.
    pub(crate) fn sink(self: &Arc<Self>) -> crate::builder::TrafficSink {
        let counters = self.clone();
        Arc::new(move |tx: u64, rx: u64| {
            counters.tx.fetch_add(tx, Ordering::Relaxed);
            counters.rx.fetch_add(rx, Ordering::Relaxed);
        })
    }

    pub(crate) fn snapshot(&self) -> BandwidthTotals {
        BandwidthTotals {
            tx_bytes: self.tx.load(Ordering::Relaxed),
            rx_bytes: self.rx.load(Ordering::Relaxed),
        }
    }
}
