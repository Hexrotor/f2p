// Copyright 2021 Protocol Labs.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! [`NetworkBehaviour`] to act as a direct connection upgrade through relay node.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    net::{Ipv4Addr, Ipv6Addr},
    task::{Context, Poll},
};

use either::Either;
use hashlink::LruCache;
use libp2p_core::{
    Endpoint, Multiaddr, connection::ConnectedPoint, multiaddr::Protocol, transport::PortUse,
};
use libp2p_identity::PeerId;
use libp2p_swarm::{
    ConnectionDenied, ConnectionHandler, ConnectionId, NetworkBehaviour, NewExternalAddrCandidate,
    NotifyHandler, THandler, THandlerInEvent, THandlerOutEvent, ToSwarm,
    behaviour::{ConnectionClosed, DialFailure, FromSwarm},
    dial_opts::{self, DialOpts},
    dummy,
};
use thiserror::Error;

use crate::{handler, protocol};

pub(crate) const MAX_NUMBER_OF_UPGRADE_ATTEMPTS: u8 = 3;

/// The events produced by the [`Behaviour`].
#[derive(Debug)]
pub struct Event {
    pub remote_peer_id: PeerId,
    pub result: Result<ConnectionId, Error>,
}

#[derive(Debug, Error)]
#[error("Failed to hole-punch connection: {inner}")]
pub struct Error {
    inner: InnerError,
}

#[derive(Debug, Error)]
enum InnerError {
    #[error("Giving up after {0} dial attempts")]
    AttemptsExceeded(u8),
    #[error("Inbound stream error: {0}")]
    InboundError(protocol::inbound::Error),
    #[error("Outbound stream error: {0}")]
    OutboundError(protocol::outbound::Error),
}

pub struct Behaviour {
    /// Queue of actions to return when polled.
    queued_events: VecDeque<ToSwarm<Event, Either<handler::relayed::Command, Infallible>>>,

    /// All direct (non-relayed) connections.
    direct_connections: HashMap<PeerId, HashSet<ConnectionId>>,

    address_candidates: Candidates,

    direct_to_relayed_connections: HashMap<ConnectionId, ConnectionId>,

    /// Indexed by the [`ConnectionId`] of the relayed connection and
    /// the [`PeerId`] we are trying to establish a direct connection to.
    outgoing_direct_connection_attempts: HashMap<(ConnectionId, PeerId), u8>,

    /// Whether the hole-punch service has been enabled.
    ///
    /// go-libp2p does not register `/libp2p/dcutr` — and therefore does not
    /// accept or initiate a single DCUtR exchange — until the host has at least
    /// one *public* direct address (`holepunch/svc.go:113-143`). Until then a
    /// node behind a NAT would advertise a protocol it cannot use, and every
    /// inbound relayed connection would trigger a pointless hole-punch attempt.
    ///
    /// Once set, the latch never clears: go's `waitForPublicAddr` breaks out of
    /// its polling loop for good (`svc.go:126-131`).
    enabled: bool,

    /// Whether this behaviour is allowed to enable itself. Defaults to `true`.
    /// `set_enabled(false)` keeps the service disabled even when a public
    /// address becomes available.
    auto_enable: bool,
}

impl Behaviour {
    pub fn new(local_peer_id: PeerId) -> Self {
        Behaviour {
            queued_events: Default::default(),
            direct_connections: Default::default(),
            address_candidates: Candidates::new(local_peer_id),
            direct_to_relayed_connections: Default::default(),
            outgoing_direct_connection_attempts: Default::default(),
            enabled: false,
            auto_enable: true,
        }
    }

    /// Turn the service on or off explicitly.
    ///
    /// `false` also stops it from enabling itself on a later public address,
    /// i.e. it is the operator switch. `true` is the go latch: the caller has
    /// decided the node is publicly reachable.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.auto_enable = false;
        }
    }

    /// go's `waitForPublicAddr` (`holepunch/svc.go:113-143`): enable once a
    /// public, non-relayed address is known.
    ///
    /// go feeds this from `HolePunchAddrs()` — the host's direct public
    /// addresses, reachable or unreachable, plus addresses observed by even a
    /// single peer (`addrs_manager.go:486-499`). The rust equivalents are the
    /// listen and confirmed-external addresses flowing through `FromSwarm`; a
    /// relay reservation is excluded because its address carries
    /// `/p2p-circuit`, which a hole punch cannot dial.
    fn maybe_enable(&mut self, addr: &Multiaddr) {
        if self.enabled || !self.auto_enable {
            return;
        }
        if addr.iter().any(|p| p == Protocol::P2pCircuit) {
            return;
        }
        if is_public_addr(addr) {
            self.enabled = true;
        }
    }

    fn observed_addresses(&self) -> Vec<Multiaddr> {
        self.address_candidates.iter().cloned().collect()
    }

    fn on_dial_failure(
        &mut self,
        DialFailure {
            peer_id,
            connection_id: failed_direct_connection,
            ..
        }: DialFailure,
    ) {
        let Some(peer_id) = peer_id else {
            return;
        };

        let Some(relayed_connection_id) = self
            .direct_to_relayed_connections
            .get(&failed_direct_connection)
        else {
            return;
        };

        let Some(attempt) = self
            .outgoing_direct_connection_attempts
            .get(&(*relayed_connection_id, peer_id))
        else {
            return;
        };

        if *attempt < MAX_NUMBER_OF_UPGRADE_ATTEMPTS {
            self.queued_events.push_back(ToSwarm::NotifyHandler {
                handler: NotifyHandler::One(*relayed_connection_id),
                peer_id,
                event: Either::Left(handler::relayed::Command::Connect),
            })
        } else {
            self.queued_events.extend([ToSwarm::GenerateEvent(Event {
                remote_peer_id: peer_id,
                result: Err(Error {
                    inner: InnerError::AttemptsExceeded(MAX_NUMBER_OF_UPGRADE_ATTEMPTS),
                }),
            })]);
        }
    }

    fn on_connection_closed(
        &mut self,
        ConnectionClosed {
            peer_id,
            connection_id,
            endpoint: connected_point,
            ..
        }: ConnectionClosed,
    ) {
        if !connected_point.is_relayed() {
            let connections = self
                .direct_connections
                .get_mut(&peer_id)
                .expect("Peer of direct connection to be tracked.");
            connections
                .remove(&connection_id)
                .then_some(())
                .expect("Direct connection to be tracked.");
            if connections.is_empty() {
                self.direct_connections.remove(&peer_id);
            }
        }
    }
}

impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = Either<handler::relayed::Handler, dummy::ConnectionHandler>;
    type ToSwarm = Event;

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        if is_relayed(local_addr) {
            // go has not registered the protocol at all until the service is
            // enabled, so a relayed connection never becomes upgradeable
            // (`holepunch/svc.go:113-143`).
            if !self.enabled {
                return Ok(Either::Right(dummy::ConnectionHandler));
            }
            let connected_point = ConnectedPoint::Listener {
                local_addr: local_addr.clone(),
                send_back_addr: remote_addr.clone(),
            };
            let mut handler =
                handler::relayed::Handler::new(connected_point, self.observed_addresses());
            handler.on_behaviour_event(handler::relayed::Command::Connect);

            // TODO: We could make two `handler::relayed::Handler` here, one inbound one outbound.
            return Ok(Either::Left(handler));
        }
        self.direct_connections
            .entry(peer)
            .or_default()
            .insert(connection_id);

        assert!(
            !self
                .direct_to_relayed_connections
                .contains_key(&connection_id),
            "state mismatch"
        );

        Ok(Either::Right(dummy::ConnectionHandler))
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role_override: Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        if is_relayed(addr) {
            if !self.enabled {
                return Ok(Either::Right(dummy::ConnectionHandler));
            }
            return Ok(Either::Left(handler::relayed::Handler::new(
                ConnectedPoint::Dialer {
                    address: addr.clone(),
                    role_override,
                    port_use,
                },
                self.observed_addresses(),
            ))); // TODO: We could make two `handler::relayed::Handler` here, one inbound one
            // outbound.
        }

        self.direct_connections
            .entry(peer)
            .or_default()
            .insert(connection_id);

        // Whether this is a connection requested by this behaviour.
        if let Some(&relayed_connection_id) = self.direct_to_relayed_connections.get(&connection_id)
        {
            if role_override == Endpoint::Listener {
                assert!(
                    self.outgoing_direct_connection_attempts
                        .remove(&(relayed_connection_id, peer))
                        .is_some(),
                    "state mismatch"
                );
            }

            self.queued_events.extend([ToSwarm::GenerateEvent(Event {
                remote_peer_id: peer,
                result: Ok(connection_id),
            })]);
        }
        Ok(Either::Right(dummy::ConnectionHandler))
    }

    fn on_connection_handler_event(
        &mut self,
        event_source: PeerId,
        connection_id: ConnectionId,
        handler_event: THandlerOutEvent<Self>,
    ) {
        let relayed_connection_id = match handler_event.as_ref() {
            Either::Left(_) => connection_id,
            Either::Right(_) => match self.direct_to_relayed_connections.get(&connection_id) {
                None => {
                    // If the connection ID is unknown to us, it means we didn't create it so ignore
                    // any event coming from it.
                    return;
                }
                Some(relayed_connection_id) => *relayed_connection_id,
            },
        };

        match handler_event {
            Either::Left(handler::relayed::Event::InboundConnectNegotiated { remote_addrs }) => {
                tracing::debug!(target=%event_source, addresses=?remote_addrs, "Attempting to hole-punch as dialer");

                let opts = DialOpts::peer_id(event_source)
                    .addresses(remote_addrs)
                    .condition(dial_opts::PeerCondition::Always)
                    .build();

                let maybe_direct_connection_id = opts.connection_id();

                self.direct_to_relayed_connections
                    .insert(maybe_direct_connection_id, relayed_connection_id);
                self.queued_events.push_back(ToSwarm::Dial { opts });
            }
            Either::Left(handler::relayed::Event::InboundConnectFailed { error }) => {
                self.queued_events.push_back(ToSwarm::GenerateEvent(Event {
                    remote_peer_id: event_source,
                    result: Err(Error {
                        inner: InnerError::InboundError(error),
                    }),
                }));
            }
            Either::Left(handler::relayed::Event::OutboundConnectFailed { error }) => {
                self.queued_events.push_back(ToSwarm::GenerateEvent(Event {
                    remote_peer_id: event_source,
                    result: Err(Error {
                        inner: InnerError::OutboundError(error),
                    }),
                }));

                // Maybe treat these as transient and retry?
            }
            Either::Left(handler::relayed::Event::OutboundConnectNegotiated { remote_addrs }) => {
                tracing::debug!(target=%event_source, addresses=?remote_addrs, "Attempting to hole-punch as listener");

                let opts = DialOpts::peer_id(event_source)
                    .condition(dial_opts::PeerCondition::Always)
                    .addresses(remote_addrs)
                    .override_role()
                    .build();

                let maybe_direct_connection_id = opts.connection_id();

                self.direct_to_relayed_connections
                    .insert(maybe_direct_connection_id, relayed_connection_id);
                *self
                    .outgoing_direct_connection_attempts
                    .entry((relayed_connection_id, event_source))
                    .or_default() += 1;
                self.queued_events.push_back(ToSwarm::Dial { opts });
            }
            Either::Right(never) => libp2p_core::util::unreachable(never),
        };
    }

    #[tracing::instrument(level = "trace", name = "NetworkBehaviour::poll", skip(self))]
    fn poll(&mut self, _: &mut Context<'_>) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        if let Some(event) = self.queued_events.pop_front() {
            return Poll::Ready(event);
        }

        Poll::Pending
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        match event {
            FromSwarm::ConnectionClosed(connection_closed) => {
                self.on_connection_closed(connection_closed)
            }
            FromSwarm::DialFailure(dial_failure) => self.on_dial_failure(dial_failure),
            FromSwarm::NewExternalAddrCandidate(NewExternalAddrCandidate { addr }) => {
                // go never records these observations in the first place
                // (`observedaddrs/manager.go:364-383`): a relayed observation is
                // the address of the relay, not of us, and an RFC 6052 NAT64
                // observation is specific to the peer that converted it. Both
                // are dropped before `HolePunchAddrs()` ever sees them, so they
                // must not enable the service here either.
                if is_relayed(addr) || is_nat64(addr) {
                    return;
                }
                self.address_candidates.add(addr.clone());
                self.maybe_enable(addr);
            }
            // A confirmed external address is by definition one the host
            // believes is reachable, so it is the strongest form of go's
            // `HolePunchAddrs()` input.
            FromSwarm::ExternalAddrConfirmed(confirmed) => self.maybe_enable(confirmed.addr),
            // A listen address can itself be public (a node with a routable IP
            // and no NAT), which is exactly what go's `DirectAddrs()` contains
            // (`addrs_manager.go:501-506`).
            FromSwarm::NewListenAddr(listen) => self.maybe_enable(listen.addr),
            _ => {}
        }
    }
}

/// Stores our address candidates.
///
/// We use an [`LruCache`] to favor addresses that are reported more often.
/// When attempting a hole-punch, we will try more frequent addresses first.
/// Most of these addresses will come from observations by other nodes (via e.g. the identify
/// protocol). More common observations mean a more likely stable port-mapping and thus a higher
/// chance of a successful hole-punch.
struct Candidates {
    inner: LruCache<Multiaddr, ()>,
    me: PeerId,
}

impl Candidates {
    fn new(me: PeerId) -> Self {
        Self {
            inner: LruCache::new(20),
            me,
        }
    }

    fn add(&mut self, mut address: Multiaddr) {
        if is_relayed(&address) {
            return;
        }

        if address.iter().last() != Some(Protocol::P2p(self.me)) {
            address.push(Protocol::P2p(self.me));
        }

        self.inner.insert(address, ());
    }

    fn iter(&self) -> impl Iterator<Item = &Multiaddr> {
        self.inner.iter().map(|(a, _)| a)
    }
}

fn is_relayed(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| p == Protocol::P2pCircuit)
}

/// go-multiaddr's `IsNAT64IPv4ConvertedIPv6Addr` (`net/ip.go:139-145`): the
/// leading component is an IPv6 address in one of the NAT64 prefixes
/// (`private.go:56-59`, RFC 8215 and RFC 6052). go's observed-address manager
/// drops such observations (`observedaddrs/manager.go:374-377`), because an
/// address translated by a peer's NAT64 is specific to that peer, not publicly
/// routable.
fn is_nat64(addr: &Multiaddr) -> bool {
    matches!(addr.iter().next(), Some(Protocol::Ip6(ip)) if in_addr_range_v6(ip, &NAT64))
}

/// go-multiaddr's `IsPublicAddr` (`go-multiaddr/net/private.go:114-167`), which
/// is what `HolePunchAddrs()` filters on (`addrs_manager.go:498`).
///
/// Only the IP and DNS branches can make an address public: go's `ForEach`
/// callback returns `false` for every other component, which stops the
/// iteration at the first one (`private.go:118-165`). So `/p2p-circuit/ip4/…`
/// is **not** public to go, and must not be here either.
fn is_public_addr(addr: &Multiaddr) -> bool {
    for component in addr.iter() {
        match component {
            Protocol::Ip4(ip) => {
                return !in_addr_range_v4(ip, &PRIVATE4) && !in_addr_range_v4(ip, &UNROUTABLE4);
            }
            Protocol::Ip6(ip) => {
                // IP6 documentation prefix is a subset of global unicast, so
                // the unroutable set is subtracted (`private.go:125-134`).
                // A private or link-local IPv6 address is outside 2000::/3, so
                // the global-unicast check already excludes it.
                let public_unicast =
                    in_addr_range_v6(ip, &GLOBAL_UNICAST) && !in_addr_range_v6(ip, &UNROUTABLE6);
                // RFC 8215 / RFC 6052 NAT64 prefixes. go counts these public
                // because a false negative is worse than a false positive
                // (`private.go:135-142`).
                return public_unicast || in_addr_range_v6(ip, &NAT64);
            }
            // `P_IP6ZONE` is the one component go skips and keeps iterating
            // (`private.go:120-121`).
            Protocol::Ip6zone(_) => {}
            Protocol::Dns(name)
            | Protocol::Dns4(name)
            | Protocol::Dns6(name)
            | Protocol::Dnsaddr(name) => {
                return !is_subdomain(&name, ".localhost")
                    && !UNRESOLVABLE_DOMAINS
                        .iter()
                        .any(|d| is_subdomain(&name, d))
                    && !PRIVATE_USE_DOMAINS.iter().any(|d| is_subdomain(&name, d));
            }
            // Any other leading component ends the iteration with `false`.
            _ => return false,
        }
    }
    false
}

/// go's `isSubdomain` (`private.go:172-174`): `child` equals `parent[1..]` or
/// ends with `parent`.
fn is_subdomain(child: &str, parent: &str) -> bool {
    child.ends_with(parent) || Some(child) == parent.strip_prefix('.')
}

fn in_addr_range_v4(ip: Ipv4Addr, ranges: &[([u8; 4], u8)]) -> bool {
    let octets = ip.octets();
    ranges.iter().any(|(net, prefix)| {
        let mask = if *prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(*prefix))
        };
        (u32::from_be_bytes(octets) & mask) == (u32::from_be_bytes(*net) & mask)
    })
}

fn in_addr_range_v6(ip: Ipv6Addr, ranges: &[([u8; 16], u8)]) -> bool {
    let octets = ip.octets();
    ranges.iter().any(|(net, prefix)| {
        let bytes = usize::from(*prefix) / 8;
        let bits = u32::from(*prefix) % 8;
        if octets[..bytes] != net[..bytes] {
            return false;
        }
        if bits == 0 {
            return true;
        }
        let mask = u8::MAX << (8 - bits);
        (octets[bytes] & mask) == (net[bytes] & mask)
    })
}

/// `privateCIDR4` (`go-multiaddr/net/private.go:12-22`).
const PRIVATE4: [([u8; 4], u8); 6] = [
    ([127, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([172, 16, 0, 0], 12),
    ([192, 168, 0, 0], 16),
    // link-local, where Windows parks an APIPA address.
    ([169, 254, 0, 0], 16),
];

/// `unroutableCIDR4` (`private.go:34-45`). Note that 169.254.0.0/16 is in go's
/// *private* list, not this one.
const UNROUTABLE4: [([u8; 4], u8); 10] = [
    ([0, 0, 0, 0], 8),
    ([192, 0, 0, 0], 26),
    ([192, 0, 2, 0], 24),
    ([192, 88, 99, 0], 24),
    ([198, 18, 0, 0], 15),
    ([198, 51, 100, 0], 24),
    ([203, 0, 113, 0], 24),
    ([224, 0, 0, 0], 4),
    ([240, 0, 0, 0], 4),
    ([255, 255, 255, 255], 32),
];

/// `unroutableCIDR6` (`private.go:46-49`).
const UNROUTABLE6: [([u8; 16], u8); 2] = [
    ([0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8),
    (
        [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        32,
    ),
];

/// `globalUnicastCIDR6` (`private.go:51-54`).
const GLOBAL_UNICAST: [([u8; 16], u8); 1] = [(
    [0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    3,
)];

/// `nat64CIDRs` (`private.go:56-59`).
const NAT64: [([u8; 16], u8); 2] = [
    (
        [0x00, 0x64, 0xff, 0x9b, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        48,
    ),
    (
        [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        96,
    ),
];

/// `unResolvableDomains` (`private.go:65-73`).
const UNRESOLVABLE_DOMAINS: [&str; 3] = [".in-addr.arpa", ".ip6.arpa", ".invalid"];

/// `privateUseDomains` (`private.go:78-87`).
const PRIVATE_USE_DOMAINS: [&str; 3] = [".home.arpa", ".local", ".test"];
