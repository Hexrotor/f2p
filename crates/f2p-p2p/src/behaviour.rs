//! Composed `NetworkBehaviour` for the node: Kademlia, identify, circuit relay
//! v2 (client and server), DCUtR, AutoNAT, raw application streams, and the
//! resource manager.

use std::time::Duration;

use libp2p::{
    PeerId, autonat, dcutr, identify,
    kad::{self, store::MemoryStore},
    relay,
    swarm::NetworkBehaviour,
};

#[derive(NetworkBehaviour)]
pub(crate) struct Behaviour {
    pub kad: kad::Behaviour<MemoryStore>,
    pub identify: identify::Behaviour,
    /// Circuit-relay v2 client. Production of `/p2p-circuit` addresses.
    pub relay_client: relay::client::Behaviour,
    /// Circuit-relay v2 server. Production of `/p2p-circuit` addresses.
    ///
    /// A node with no public address still needs a relay to be reachable at
    /// all. The field is always constructed because the derive macro requires a
    /// `NetworkBehaviour` field; disabled means
    /// `relay_server_config_disabled()`, i.e. zero reservations and circuits.
    pub relay_server: relay::Behaviour,
    /// DCUtR hole punching, only meaningful once a relayed connection exists.
    pub dcutr: dcutr::Behaviour,
    /// AutoNAT: lets us learn whether we are publicly reachable.
    pub autonat: autonat::Behaviour,
    /// The application's own protocol handlers, used for inbound and outbound
    /// streams. See [`crate::stream`].
    pub stream: crate::stream::RawStreams,
    /// Resource-manager wiring. The derive macro runs every field's
    /// `handle_pending_inbound_connection`, which is how the per-IP limits and
    /// the system/transient connection budgets are enforced.
    pub rcmgr: crate::rcmgr::Rcmgr,
}

impl Behaviour {
    /// The resource manager, used by the node's periodic `gc`.
    pub(crate) fn rcmgr(&mut self) -> &crate::rcmgr::Rcmgr {
        &self.rcmgr
    }

    pub fn new(
        local_peer_id: PeerId,
        relay_client: relay::client::Behaviour,
        relay_server: relay::Behaviour,
        kad: kad::Behaviour<MemoryStore>,
        identify: identify::Behaviour,
        hole_punching: bool,
        rcmgr: Option<crate::rcmgr::ResourceManager>,
    ) -> Self {
        let mut dcutr = dcutr::Behaviour::new(local_peer_id);
        // Disabling hole punching leaves `/libp2p/dcutr` unregistered; the
        // service stays disabled even once a public address appears.
        if !hole_punching {
            dcutr.set_enabled(false);
        }
        // The behaviour enforces the connection budgets through the derive
        // macro's per-field `handle_pending_inbound_connection`; the stream
        // behaviour needs the same manager for its stream scopes.
        let rcmgr = match rcmgr {
            Some(rm) => crate::rcmgr::Rcmgr::with_manager(rm),
            None => crate::rcmgr::Rcmgr::new(),
        };
        let mut stream = crate::stream::RawStreams::new();
        stream.set_rcmgr(rcmgr.inner());
        Self {
            kad,
            identify,
            // No ping behaviour is installed; liveness comes from yamux's idle
            // PING at `KeepAliveInterval = 30 s`. The vendored yamux
            // implements that, so a stream-based `ping::Behaviour` is not
            // needed.
            relay_client,
            relay_server,
            dcutr,
            autonat: autonat::Behaviour::new(local_peer_id, autonat_config()),
            stream,
            rcmgr,
        }
    }
}

/// AutoNAT settings for the node.
///
/// The probe-side defaults are already the intended ones (15 s boot delay, 90 s
/// retry, 15 min refresh, 30 s request timeout, 16 addresses, 30/3 client
/// throttling), so this only overrides the client throttling window: the
/// intended limit is a **one-minute** sliding window, while rust-libp2p counts
/// over one second. Leaving the shorter window would let a peer behind a shared
/// NAT answer 60× more dial-backs than intended.
fn autonat_config() -> autonat::Config {
    autonat::Config {
        throttle_clients_period: Duration::from_secs(60),
        // Dial requests are answered by the node's own `/libp2p/autonat/1.0.0`
        // handler (`crate::nat_service`), not by this behaviour. This behaviour
        // keeps outbound-only support so the protocol is not advertised twice
        // with different semantics.
        as_server: false,
        ..Default::default()
    }
}

/// Circuit-relay v2 server limits.
///
/// The defaults are relayv2's own; the limits are loosened so that a NAT behind
/// a shared carrier exit does not starve peers.
pub fn relay_server_config() -> relay::Config {
    relay::Config {
        max_reservations: 256,
        max_reservations_per_peer: 4,
        reservation_duration: Duration::from_secs(60 * 60),
        max_circuits: 16,
        ..Default::default()
    }
}

/// A relay server that grants nothing.
///
/// The derive macro cannot skip a field, so "relay server disabled" has to be a
/// behaviour that refuses every reservation and circuit.
pub fn relay_server_disabled() -> relay::Config {
    relay::Config {
        max_reservations: 0,
        max_reservations_per_peer: 0,
        max_circuits: 0,
        ..Default::default()
    }
}
