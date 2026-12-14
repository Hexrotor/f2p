//! A node API over rust-libp2p.
//!
//! The public surface is a host/DHT API: no `Swarm`, `SwarmEvent`,
//! `NetworkBehaviour`, `Poll` or `Pin` appears outside this crate.

// `#[derive(NetworkBehaviour)]` expands to a `match self { ... => unreachable!() }`
// whose arms rustc 1.100 proves unreachable, so `unreachable_code` fires on the
// derive's own output. The allow covers only that expansion.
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
pub use error::{Error, RelaySeedError, Result};
pub use node_handle::{Node, RelayPolicy};
pub use peer_info::PeerInfo;
pub use stream::{InboundStream, InboundStreams, Stream};
pub use traffic::BandwidthTotals;

/// Compact peer ID used in logs and summaries.
pub fn short_peer_id(peer: &libp2p::PeerId) -> String {
    let text = peer.to_string();
    if text.len() <= 10 {
        format!("<peer.ID {text}>")
    } else if text.is_ascii() {
        format!("<peer.ID {}*{}>", &text[..2], &text[text.len() - 6..])
    } else {
        format!("<peer.ID {text}>")
    }
}

/// Shortens every Peer ID appearing as a token inside free-form error text
/// (for example the peer addresses or `WrongPeerId` values the swarm prints).
pub(crate) fn redact_peer_addrs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let token_end = rest
            .find(|character: char| !character.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        if token_end > 0 {
            let token = &rest[..token_end];
            if token.len() > 10
                && let Ok(peer) = token.parse::<libp2p::PeerId>()
            {
                out.push_str(&short_peer_id(&peer));
            } else {
                out.push_str(token);
            }
            rest = &rest[token_end..];
        } else {
            let character = rest.chars().next().unwrap_or_default();
            out.push(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    out
}

/// A short-lived address, e.g. one learned from LAN discovery, expires after
/// two minutes.
pub const TEMP_ADDR_TTL: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// An address for a peer we recently talked to is kept for fifteen minutes.
pub const RECENTLY_CONNECTED_ADDR_TTL: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);
