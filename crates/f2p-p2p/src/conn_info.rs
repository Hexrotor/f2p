//! Per-connection information.
//!
//! A connection exposes its direction, open time, relay and limit flags, the
//! stream count and the transport. A caller that has to decide "can this
//! session use a direct path" enumerates the peer's connections and judges
//! each one; a per-peer boolean cannot express that.

use std::time::{Duration, SystemTime};

use libp2p::{Multiaddr, PeerId, multiaddr::Protocol};

/// Which side opened the connection.
///
/// There is no unknown state: a recorded connection always knows which side
/// dialled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnDirection {
    /// The remote peer dialled us.
    Inbound,
    /// We dialled the remote peer.
    Outbound,
}

/// One live connection.
///
/// A peer can have several at once: [`crate::Node::conns_to_peer`] returns all
/// of them, and [`crate::Node::conns`] returns every connection the node holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnInfo {
    /// The remote peer.
    pub peer_id: PeerId,
    /// Who opened the connection.
    pub direction: ConnDirection,
    /// Whether a circuit-relay transport carried this connection, i.e. whether
    /// the connection's address contains `/p2p-circuit`.
    ///
    /// The address check is the **mandatory** half, not a fallback: a relay
    /// negotiated with infinite limits sends no limit, so the limited flag is
    /// never set for it while the data still rides the circuit. A caller that
    /// trusted the limited flag alone would misroute that session's traffic as
    /// direct. `ConnectedPoint::is_relayed()` performs the address check, so
    /// this field is the correct answer, not an approximation.
    ///
    /// The limited flag itself is a separate signal: see [`Self::limited`].
    pub relayed: bool,
    /// The relay's `CONNECT`/`RESERVE` reply carried a limit for this circuit.
    ///
    /// Distinct from [`Self::relayed`] on purpose: a circuit is relayed whether
    /// or not the relay imposed a limit, and an infinite-limits relay sets this
    /// to `false` while `relayed` stays `true`. A caller deciding "can this path
    /// carry session data" wants `relayed`; a caller deciding "will the relay
    /// cut it off on its own" wants this one.
    pub limited: bool,
    /// The limit's duration.
    ///
    /// `None` when the relay sent no limit, or sent one without a duration.
    pub limit_duration: Option<Duration>,
    /// The per-direction byte cap.
    pub limit_data: Option<u64>,
    /// The connection's remote address.
    ///
    /// For an outbound connection this is the dialled address; for an inbound
    /// one it is the peer's source address (`send_back_addr`). An inbound
    /// circuit therefore reports a bare `/p2p/<peer>` here; the circuit
    /// address `/p2p/<relay>/p2p-circuit` appears in [`Self::local_addr`]
    /// instead. Use [`Self::relayed`] rather than inspecting either address to
    /// classify the connection.
    pub remote_addr: Multiaddr,
    /// The local address, when the transport reported one.
    ///
    /// `None` for every outbound connection. This is a structural gap in
    /// rust-libp2p, not a choice made here: `ConnectedPoint::Dialer` carries
    /// only the dialled `address`, `role_override` and `port_use` — no local
    /// socket address. The dialing transport owns the socket and knows the
    /// local half, but rust-libp2p hands the connection to the swarm after the
    /// transport is done with it, and the swarm API does not carry that
    /// address. `PortUse::Reuse` implies the port was known at dial time, but
    /// rust never surfaces it in `ConnectedPoint`.
    ///
    /// Filling this would mean recording the local address in the transport
    /// layer of every transport crate, which is a separate piece of work. The
    /// field is `None` rather than fabricated, so a caller can tell "unknown"
    /// from "the loopback address".
    ///
    /// Nothing in this crate reads it; the observed-address gate is the
    /// identify behaviour's job here, not this struct's.
    ///
    /// For an inbound circuit this is the full `/p2p/<relay>/p2p-circuit`
    /// address the listener accepted on, which is what makes an inbound relayed
    /// connection identifiable from outside. Inbound connections always have
    /// it: `ConnectedPoint::Listener` carries `local_addr`.
    pub local_addr: Option<Multiaddr>,
    /// The transport name, e.g. `"tcp"`, `"quic-v1"` or `"p2p-circuit"`.
    ///
    /// A relayed connection reports the circuit transport, hiding the hop's;
    /// this crate applies the same rule.
    ///
    /// The security and multiplexer protocol ids are not included:
    /// rust-libp2p does not expose the negotiated upgrade of an established
    /// connection, so those two are omitted rather than guessed from the
    /// builder's configuration.
    pub transport: String,
    /// When the connection was opened.
    pub opened: SystemTime,
    /// Streams open on **this** connection.
    pub num_streams: usize,
}

/// Transport naming for a connection, following the names each transport
/// reports.
///
/// A relayed connection reports `p2p-circuit` regardless of the hop's
/// transport.
///
/// The recognised protocols are TCP, `quic-v1`, the draft `quic`,
/// `webrtc-direct`, and `webtransport`. Any other address yields an empty
/// string rather than a guess — this crate builds no other transport, so an
/// empty value means "not one of the transports this crate can be configured
/// with".
pub(crate) fn transport_name(relayed: bool, addr: Option<&Multiaddr>) -> String {
    if relayed {
        return "p2p-circuit".to_string();
    }
    let Some(addr) = addr else {
        return String::new();
    };
    for p in addr.iter() {
        match p {
            Protocol::QuicV1 => return "quic-v1".to_string(),
            Protocol::Quic => return "quic".to_string(),
            Protocol::Tcp(_) => return "tcp".to_string(),
            Protocol::WebTransport => return "webtransport".to_string(),
            Protocol::WebRTCDirect => return "webrtc-direct".to_string(),
            _ => {}
        }
    }
    String::new()
}
