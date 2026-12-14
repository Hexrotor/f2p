//! A node API over rust-libp2p.
//!
//! The public surface is a host/DHT API: no `Swarm`, `SwarmEvent`,
//! `NetworkBehaviour`, `Poll` or `Pin` appears outside this crate.

// `#[derive(NetworkBehaviour)]` expands to a `match self { ... => unreachable!() }`
// whose arms rustc 1.100 proves unreachable, so `unreachable_code` fires on the
// derive's own output. Everything flagged inside this crate comes from that
// expansion; the hand-written `unreachable` calls were rewritten as plain `?`.
#![allow(unreachable_code)]

mod autonat_v2;
pub mod autorelay;
mod backoff;
mod behaviour;
pub mod builder;
mod command;
mod conn_info;
mod connmgr;
pub mod dht;
pub mod error;
mod multiaddr_ext;
mod nat;
mod nat_service;
mod node;
mod node_handle;
pub mod peer_info;
pub mod rcmgr;
mod rcmgr_limits;
mod stream;
mod traffic;

#[cfg(test)]
mod tests;

pub use autonat_v2::{AutoNatV2Timing, Reachability, ReachabilityResult, Request};
pub use autorelay::Config as AutoRelayConfig;
pub use builder::{DhtConfig, NodeBuilder};
pub use conn_info::{ConnDirection, ConnInfo};
pub use dht::bootstrap_peers::{DEFAULT_BOOTSTRAP_PEER_ADDRS, default_bootstrap_peers};
pub use error::{Error, Result};
pub use node_handle::{Node, RelayPolicy};
pub use peer_info::PeerInfo;
pub use stream::{InboundStream, InboundStreams, Stream};
pub use traffic::BandwidthTotals;

/// A short-lived address, e.g. one learned from LAN discovery, expires after
/// two minutes.
pub const TEMP_ADDR_TTL: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// An address for a peer we recently talked to is kept for fifteen minutes.
pub const RECENTLY_CONNECTED_ADDR_TTL: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);
