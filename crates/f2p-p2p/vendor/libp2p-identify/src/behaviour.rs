// Copyright 2018 Parity Technologies (UK) Ltd.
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

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    num::NonZeroUsize,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use libp2p_core::{
    ConnectedPoint, Endpoint, Multiaddr,
    multiaddr::{self, Protocol},
    transport::PortUse,
};
use libp2p_identity::{Keypair, PeerId, PublicKey};
use libp2p_swarm::{
    _address_translation, ConnectionDenied, ConnectionId, DialError, ExternalAddresses,
    ListenAddresses, NetworkBehaviour, NotifyHandler, PeerAddresses, StreamUpgradeError, THandler,
    THandlerInEvent, THandlerOutEvent, ToSwarm,
    behaviour::{ConnectionClosed, ConnectionEstablished, DialFailure, FromSwarm},
};

use crate::{
    handler::{self, Handler, InEvent},
    protocol::{Info, UpgradeError},
};

/// Whether an [`Multiaddr`] is a valid for the QUIC transport.
fn is_quic_addr(addr: &Multiaddr, v1: bool) -> bool {
    use Protocol::*;
    let mut iter = addr.iter();
    let Some(first) = iter.next() else {
        return false;
    };
    let Some(second) = iter.next() else {
        return false;
    };
    let Some(third) = iter.next() else {
        return false;
    };
    let fourth = iter.next();
    let fifth = iter.next();

    matches!(first, Ip4(_) | Ip6(_) | Dns(_) | Dns4(_) | Dns6(_))
        && matches!(second, Udp(_))
        && if v1 {
            matches!(third, QuicV1)
        } else {
            matches!(third, Quic)
        }
        && matches!(fourth, Some(P2p(_)) | None)
        && fifth.is_none()
}

fn is_tcp_addr(addr: &Multiaddr) -> bool {
    use Protocol::*;

    let mut iter = addr.iter();

    let Some(first) = iter.next() else {
        return false;
    };

    let Some(second) = iter.next() else {
        return false;
    };

    matches!(first, Ip4(_) | Ip6(_) | Dns(_) | Dns4(_) | Dns6(_)) && matches!(second, Tcp(_))
}

/// Whether any component is `/p2p-circuit`.
///
/// An observation carrying it is the relay's address, not ours: go's
/// `isRelayedAddress` drops exactly these before they reach the observed-address
/// manager (`p2p/host/observedaddrs/manager.go:379-383`).
fn is_relayed(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| p == Protocol::P2pCircuit)
}

/// go-multiaddr's `IsNAT64IPv4ConvertedIPv6Addr` (`net/ip.go:139-145`): the
/// leading component is an IPv6 address in one of the NAT64 prefixes
/// (`net/private.go:56-59`, RFC 8215 `64:ff9b:1::/48` and RFC 6052
/// `64:ff9b::/96`). go drops such observations
/// (`observedaddrs/manager.go:374-377`): the address is specific to the peer
/// that did the translation.
fn is_nat64(addr: &Multiaddr) -> bool {
    let Some(Protocol::Ip6(ip)) = addr.iter().next() else {
        return false;
    };
    let bytes = ip.octets();
    let rfc6052 = bytes[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0];
    let rfc8215 = bytes[..6] == [0x00, 0x64, 0xff, 0x9b, 0, 0x01];
    rfc6052 || rfc8215
}

/// go-multiaddr's `IsIPLoopback` (`net/ip.go:61-75`): after an optional
/// `/ip6zone`, the leading component is `127.0.0.0/8` or `::1`.
///
/// The IPv4-mapped form counts: go runs the address through `net.IP.To4`,
/// which unwraps `::ffff:127.x.x.x`, so the plain `Ipv6Addr::is_loopback`
/// (true only for `::1`) would miss it.
fn is_ip_loopback(addr: &Multiaddr) -> bool {
    let mut iter = addr.iter();
    let first = match iter.next() {
        Some(Protocol::Ip6zone(_)) => iter.next(),
        other => other,
    };
    match first {
        Some(Protocol::Ip4(ip)) => ip.is_loopback(),
        Some(Protocol::Ip6(ip)) => match ip.to_ipv4_mapped() {
            Some(v4) => v4.is_loopback(),
            None => ip.is_loopback(),
        },
        _ => false,
    }
}

/// go-multiaddr's `IsPrivateAddr` (`net/private.go:177-198`).
///
/// Only the first component after an optional `/ip6zone` is examined, which is
/// what go's `ma.ForEach` callback does when it returns `false` everywhere
/// except the zone case.
fn is_private_addr(addr: &Multiaddr) -> bool {
    let mut iter = addr.iter();
    let first = match iter.next() {
        Some(Protocol::Ip6zone(_)) => iter.next(),
        other => other,
    };
    match first {
        Some(Protocol::Ip4(ip)) => in_addr_range_v4(ip, &PRIVATE4),
        Some(Protocol::Ip6(ip)) => in_addr_range_v6(ip, &PRIVATE6),
        Some(Protocol::Dns(name))
        | Some(Protocol::Dns4(name))
        | Some(Protocol::Dns6(name))
        | Some(Protocol::Dnsaddr(name)) => is_subdomain(&name, ".localhost"),
        _ => false,
    }
}

/// go-multiaddr's `IsPublicAddr` (`net/private.go:116-167`).
///
/// Same iteration rule as [`is_private_addr`]: the answer comes from the first
/// component after an optional `/ip6zone`, and a component that is neither an
/// IP nor a DNS name ends the walk with `false`. `/p2p-circuit/ip4/…` is
/// therefore not public to go.
fn is_public_addr(addr: &Multiaddr) -> bool {
    let mut iter = addr.iter();
    let first = match iter.next() {
        Some(Protocol::Ip6zone(_)) => iter.next(),
        other => other,
    };
    match first {
        Some(Protocol::Ip4(ip)) => {
            !in_addr_range_v4(ip, &PRIVATE4) && !in_addr_range_v4(ip, &UNROUTABLE4)
        }
        Some(Protocol::Ip6(ip)) => {
            // The documentation prefix is a subset of the global-unicast
            // allocation, so the unroutable set is subtracted (`:125-134`).
            let public_unicast =
                in_addr_range_v6(ip, &GLOBAL_UNICAST) && !in_addr_range_v6(ip, &UNROUTABLE6);
            // go counts the NAT64 prefixes public: a false negative is worse
            // than a false positive (`:135-142`).
            public_unicast || in_addr_range_v6(ip, &NAT64)
        }
        Some(Protocol::Dns(name))
        | Some(Protocol::Dns4(name))
        | Some(Protocol::Dns6(name))
        | Some(Protocol::Dnsaddr(name)) => {
            !is_subdomain(&name, ".localhost")
                && !UNRESOLVABLE_DOMAINS.iter().any(|d| is_subdomain(&name, d))
                && !PRIVATE_USE_DOMAINS.iter().any(|d| is_subdomain(&name, d))
        }
        _ => false,
    }
}

/// go's `isSubdomain` (`net/private.go:172-174`): equal to `parent[1..]`, or
/// the child ends with `parent`.
fn is_subdomain(child: &str, parent: &str) -> bool {
    child.ends_with(parent) || Some(child) == parent.strip_prefix('.')
}

/// go's `filterAddrs` (`p2p/protocol/identify/id.go:1084-1095`), applied to a
/// peer's advertised addresses before they are believed:
///
/// ```go
/// switch {
/// case manet.IsIPLoopback(remote):     return addrs
/// case manet.IsPrivateAddr(remote):    drop loopback addresses
/// case manet.IsPublicAddr(remote):     keep only public addresses
/// default:                             return addrs
/// }
/// ```
///
/// The point is not to leak our internal addresses to a peer that cannot use
/// them: a LAN peer is told the LAN addresses and not the loopback ones, and a
/// public peer is told only the public ones.
fn filter_addrs(addrs: Vec<Multiaddr>, remote: &Multiaddr) -> Vec<Multiaddr> {
    if is_ip_loopback(remote) {
        addrs
    } else if is_private_addr(remote) {
        addrs.into_iter().filter(|a| !is_ip_loopback(a)).collect()
    } else if is_public_addr(remote) {
        addrs.into_iter().filter(is_public_addr).collect()
    } else {
        addrs
    }
}

/// The listen addresses one connection advertises, i.e. go's
/// `createBaseIdentifyResponse` loop (`id.go:652-659`):
///
/// ```go
/// viaLoopback := manet.IsIPLoopback(localAddr) || manet.IsIPLoopback(remoteAddr)
/// for _, addr := range snapshot.addrs {
///     if !viaLoopback && manet.IsIPLoopback(addr) { continue }
///     ...
/// }
/// ```
///
/// A connection that does not run over loopback never advertises a loopback
/// address, because the peer cannot reach it. A loopback connection advertises
/// everything, which is what keeps a local test network working.
///
/// Only the *unsigned* `listen_addrs` are filtered; the signed peer record
/// still carries the full set, as in go (`addrs_manager.go:347-373` builds it
/// from `publishedAddrs` with no loopback rule).
pub(crate) fn advertised_listen_addrs(
    external_addresses: &HashSet<Multiaddr>,
    via_loopback: bool,
) -> Vec<Multiaddr> {
    external_addresses
        .iter()
        .filter(|a| via_loopback || !is_ip_loopback(a))
        .cloned()
        .collect()
}

/// `privateCIDR4` (`go-multiaddr/net/private.go:12-22`).
const PRIVATE4: [([u8; 4], u8); 6] = [
    ([127, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([172, 16, 0, 0], 12),
    ([192, 168, 0, 0], 16),
    ([169, 254, 0, 0], 16),
];

/// `privateCIDR6` (`private.go:23-30`).
const PRIVATE6: [([u8; 16], u8); 3] = [
    ([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], 128),
    ([0xfc, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 7),
    ([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 10),
];

/// `unroutableCIDR4` (`private.go:34-45`).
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

fn in_addr_range_v4(ip: std::net::Ipv4Addr, ranges: &[([u8; 4], u8)]) -> bool {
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

fn in_addr_range_v6(ip: std::net::Ipv6Addr, ranges: &[([u8; 16], u8)]) -> bool {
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

/// Extract the port from a multiaddr if it contains TCP or UDP protocols.
/// This works for QUIC addresses since they use UDP underneath.
fn extract_port(addr: &Multiaddr) -> Option<Protocol<'_>> {
    addr.iter()
        .find(|p| matches!(p, Protocol::Tcp(_) | Protocol::Udp(_)))
}

/// Check if the observed port matches any of our current listening ports.
fn observed_port_matches_listening_port(
    observed: &Multiaddr,
    listen_addresses: &ListenAddresses,
) -> bool {
    let Some(observed_port) = extract_port(observed) else {
        return false;
    };

    listen_addresses
        .iter()
        .any(|addr| extract_port(addr).as_ref() == Some(&observed_port))
}

/// Network behaviour that automatically identifies nodes periodically, returns information
/// about them, and answers identify queries from other nodes.
///
/// All external addresses of the local node supposedly observed by remotes
/// are reported via [`ToSwarm::NewExternalAddrCandidate`].
pub struct Behaviour {
    config: Config,
    /// For each peer we're connected to, the observed address to send back to it.
    connected: HashMap<PeerId, HashMap<ConnectionId, Multiaddr>>,

    /// The address a remote observed for us.
    our_observed_addresses: HashMap<ConnectionId, Multiaddr>,

    /// Pending events to be emitted when polled.
    events: VecDeque<ToSwarm<Event, InEvent>>,
    /// The addresses of all peers that we have discovered.
    discovered_peers: PeerCache,

    listen_addresses: ListenAddresses,
    external_addresses: ExternalAddresses,
    /// When set, the address set this behaviour advertises, supplied by the
    /// wrapper's `AddrsFactory` (go's `applyAddrsFactory` output). `None` keeps
    /// the behaviour's own listen + external set.
    addr_override: Option<HashSet<Multiaddr>>,
}

/// Configuration for the [`identify::Behaviour`](Behaviour).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Config {
    /// Application-specific version of the protocol family used by the peer,
    /// e.g. `ipfs/1.0.0` or `polkadot/1.0.0`.
    protocol_version: String,
    /// The key of the local node. Only the public key will be report on the wire.
    /// The behaviour will send signed [`PeerRecord`](libp2p_core::PeerRecord) in
    /// its identify message only when supplied with a keypair.
    local_key: Arc<KeyType>,
    /// Name and version of the local peer implementation, similar to the
    /// `User-Agent` header in the HTTP protocol.
    ///
    /// Defaults to `rust-libp2p/<libp2p-identify-version>`.
    agent_version: String,
    /// The interval at which identification requests are sent to
    /// the remote on established connections after the first request,
    /// i.e. the delay between identification requests.
    ///
    /// Defaults to 5 minutes.
    interval: Duration,

    /// Whether new or expired listen addresses of the local node should
    /// trigger an active push of an identify message to all connected peers.
    ///
    /// Enabling this option can result in connected peers being informed
    /// earlier about new or expired listen addresses of the local node,
    /// i.e. before the next periodic identify request with each peer.
    ///
    /// Disabled by default.
    push_listen_addr_updates: bool,

    /// How many entries of discovered peers to keep before we discard
    /// the least-recently used one.
    ///
    /// Defaults to 100
    cache_size: usize,

    /// Whether to include our listen addresses in our responses. If enabled,
    /// we will effectively only share our external addresses.
    ///
    /// Disabled by default.
    hide_listen_addrs: bool,
}

impl Config {
    /// Creates a new configuration for the identify [`Behaviour`] that
    /// advertises the given protocol version and public key.
    /// Use [`new_with_signed_peer_record`](Config::new_with_signed_peer_record) for
    /// `signedPeerRecord` support.
    pub fn new(protocol_version: String, local_public_key: PublicKey) -> Self {
        Self::new_with_key(protocol_version, local_public_key)
    }

    /// Creates a new configuration for the identify [`Behaviour`] that
    /// advertises the given protocol version and public key.
    /// The private key will be used to sign [`PeerRecord`](libp2p_core::PeerRecord)
    /// for verifiable address advertisement.
    pub fn new_with_signed_peer_record(protocol_version: String, local_keypair: &Keypair) -> Self {
        Self::new_with_key(protocol_version, local_keypair)
    }

    fn new_with_key(protocol_version: String, key: impl Into<KeyType>) -> Self {
        Self {
            protocol_version,
            agent_version: format!("rust-libp2p/{}", env!("CARGO_PKG_VERSION")),
            local_key: Arc::new(key.into()),
            interval: Duration::from_secs(5 * 60),
            push_listen_addr_updates: false,
            cache_size: 100,
            hide_listen_addrs: false,
        }
    }

    /// Configures the agent version sent to peers.
    pub fn with_agent_version(mut self, v: String) -> Self {
        self.agent_version = v;
        self
    }

    /// Configures the interval at which identification requests are
    /// sent to peers after the initial request.
    pub fn with_interval(mut self, d: Duration) -> Self {
        self.interval = d;
        self
    }

    /// Configures whether new or expired listen addresses of the local
    /// node should trigger an active push of an identify message to all
    /// connected peers.
    pub fn with_push_listen_addr_updates(mut self, b: bool) -> Self {
        self.push_listen_addr_updates = b;
        self
    }

    /// Configures the size of the LRU cache, caching addresses of discovered peers.
    pub fn with_cache_size(mut self, cache_size: usize) -> Self {
        self.cache_size = cache_size;
        self
    }

    /// Configures whether we prevent sending out our listen addresses.
    pub fn with_hide_listen_addrs(mut self, b: bool) -> Self {
        self.hide_listen_addrs = b;
        self
    }

    /// Get the protocol version of the Config.
    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// Get the local public key of the Config.
    pub fn local_public_key(&self) -> &PublicKey {
        self.local_key.public_key()
    }

    /// Get the agent version of the Config.
    pub fn agent_version(&self) -> &str {
        &self.agent_version
    }

    /// Get the interval of the Config.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Get the push listen address updates boolean value of the Config.
    pub fn push_listen_addr_updates(&self) -> bool {
        self.push_listen_addr_updates
    }

    /// Get the cache size of the Config.
    pub fn cache_size(&self) -> usize {
        self.cache_size
    }

    /// Get the hide listen address boolean value of the Config.
    pub fn hide_listen_addrs(&self) -> bool {
        self.hide_listen_addrs
    }
}

impl Behaviour {
    /// Creates a new identify [`Behaviour`].
    pub fn new(config: Config) -> Self {
        let discovered_peers = match NonZeroUsize::new(config.cache_size) {
            None => PeerCache::disabled(),
            Some(size) => PeerCache::enabled(size),
        };

        Self {
            config,
            connected: HashMap::new(),
            our_observed_addresses: Default::default(),
            events: VecDeque::new(),
            discovered_peers,
            listen_addresses: Default::default(),
            external_addresses: Default::default(),
            addr_override: None,
        }
    }

    /// Initiates an active push of the local peer information to the given peers.
    pub fn push<I>(&mut self, peers: I)
    where
        I: IntoIterator<Item = PeerId>,
    {
        for p in peers {
            if !self.connected.contains_key(&p) {
                tracing::debug!(peer=%p, "Not pushing to peer because we are not connected");
                continue;
            }

            self.events.push_back(ToSwarm::NotifyHandler {
                peer_id: p,
                handler: NotifyHandler::Any,
                event: InEvent::Push,
            });
        }
    }

    fn on_connection_established(
        &mut self,
        ConnectionEstablished {
            peer_id,
            connection_id: conn,
            endpoint,
            failed_addresses,
            ..
        }: ConnectionEstablished,
    ) {
        let addr = match endpoint {
            ConnectedPoint::Dialer { address, .. } => address.clone(),
            ConnectedPoint::Listener { send_back_addr, .. } => send_back_addr.clone(),
        };

        self.connected
            .entry(peer_id)
            .or_default()
            .insert(conn, addr);

        if let Some(cache) = self.discovered_peers.0.as_mut() {
            for addr in failed_addresses {
                cache.remove(&peer_id, addr);
            }
        }
    }

    fn all_addresses(&self) -> HashSet<Multiaddr> {
        // The wrapper's `AddrsFactory` output, when installed: go's
        // `applyAddrsFactory` is the single source of what identify advertises
        // (`addrs_manager.go:476-484`).
        if let Some(addrs) = &self.addr_override {
            return addrs.clone();
        }
        let mut addrs = HashSet::from_iter(self.external_addresses.iter().cloned());
        if !self.config.hide_listen_addrs {
            addrs.extend(self.listen_addresses.iter().cloned());
        };
        addrs
    }

    /// Overrides the address set this behaviour advertises, i.e. the output of
    /// the wrapper's `AddrsFactory` (go's `applyAddrsFactory`).
    ///
    /// The wrapper's actor runs the factory after the swarm emitted its event,
    /// so it sets the result here; every connected handler is notified exactly
    /// as a listen/external address change would notify it, and the next
    /// identify push (and the signed peer record inside each response) uses the
    /// new set. `None` restores the behaviour's own listen + external set.
    pub fn set_addr_override(&mut self, addrs: Option<HashSet<Multiaddr>>) {
        if self.addr_override == addrs {
            return;
        }
        self.addr_override = addrs;
        let change_events = self
            .connected
            .iter()
            .flat_map(|(peer, map)| map.keys().map(|id| (*peer, id)))
            .map(|(peer_id, connection_id)| ToSwarm::NotifyHandler {
                peer_id,
                handler: NotifyHandler::One(*connection_id),
                event: InEvent::AddressesChanged(self.all_addresses()),
            })
            .collect::<Vec<_>>();
        self.events.extend(change_events);
    }

    fn emit_new_external_addr_candidate_event(
        &mut self,
        _connection_id: ConnectionId,
        observed: &Multiaddr,
    ) {
        // go never records these observations: a relayed observation is the
        // relay's address, and a NAT64-translated one belongs to the peer that
        // translated it (`observedaddrs/manager.go:364-383`). Dropping them
        // here matters because `_address_translation` below replaces only the
        // first component, so an `/ip4/<relay>/…/p2p-circuit` observation would
        // otherwise become `/ip4/<relay-ip>/tcp/<our-port>` — indistinguishable
        // from a genuine port mapping, which would then enable DCUtR on a node
        // that is only reachable through a relay.
        if is_relayed(observed) || is_nat64(observed) {
            return;
        }
        if observed_port_matches_listening_port(observed, &self.listen_addresses) {
            // If the observed port matches any of our listening ports,
            // then port reuse actually worked. Use the original observed address.
            if !self.external_addresses.iter().any(|a| a == observed) {
                self.events
                    .push_back(ToSwarm::NewExternalAddrCandidate(observed.clone()));
            }
        } else {
            // The observed port doesn't match any listening port, which means
            // either this is an inbound connection or an outbound connection
            // that used an ephemeral port. Apply address translation.
            let translated_addresses = {
                let mut addrs: Vec<_> = self
                    .listen_addresses
                    .iter()
                    .filter_map(|server| {
                        if (is_tcp_addr(server) && is_tcp_addr(observed))
                            || (is_quic_addr(server, true) && is_quic_addr(observed, true))
                            || (is_quic_addr(server, false) && is_quic_addr(observed, false))
                        {
                            _address_translation(server, observed)
                        } else {
                            None
                        }
                    })
                    .collect();

                // remove duplicates
                addrs.sort_unstable();
                addrs.dedup();
                addrs
            };

            // If address translation yielded nothing, broadcast the original candidate address.
            if translated_addresses.is_empty() {
                self.events
                    .push_back(ToSwarm::NewExternalAddrCandidate(observed.clone()));
            } else {
                for addr in translated_addresses {
                    self.events
                        .push_back(ToSwarm::NewExternalAddrCandidate(addr));
                }
            }
        }
    }
}

impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = Handler;
    type ToSwarm = Event;

    fn handle_established_inbound_connection(
        &mut self,
        _: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        Ok(Handler::new(
            self.config.interval,
            peer,
            self.config.local_key.clone(),
            self.config.protocol_version.clone(),
            self.config.agent_version.clone(),
            remote_addr.clone(),
            self.all_addresses(),
            // go's `viaLoopback := manet.IsIPLoopback(localAddr) || manet.IsIPLoopback(remoteAddr)`
            // (`p2p/protocol/identify/id.go:652`). An inbound connection has
            // both halves, so this is the exact test.
            is_ip_loopback(local_addr) || is_ip_loopback(remote_addr),
        ))
    }

    fn handle_established_outbound_connection(
        &mut self,
        _connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        _: Endpoint,
        _port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        // Contrary to inbound events, outbound events are full-p2p qualified
        // so we remove /p2p/ in order to be homogeneous
        // this will avoid Autonatv2 to probe twice the same address (fully-p2p-qualified + not
        // fully-p2p-qualified)
        let mut addr = addr.clone();
        if matches!(addr.iter().last(), Some(multiaddr::Protocol::P2p(_))) {
            addr.pop();
        }

        Ok(Handler::new(
            self.config.interval,
            peer,
            self.config.local_key.clone(),
            self.config.protocol_version.clone(),
            self.config.agent_version.clone(),
            // TODO: This is weird? That is the public address we dialed,
            // shouldn't need to tell the other party?
            addr.clone(),
            self.all_addresses(),
            // An outbound connection has no local address here: rust's
            // `ConnectedPoint::Dialer` does not carry one. Reaching a loopback
            // destination necessarily used the loopback interface, so the
            // remote half alone answers go's `viaLoopback` for this side.
            is_ip_loopback(&addr),
        ))
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        match event {
            handler::Event::Identified(mut info) => {
                // Remove invalid multiaddrs.
                info.listen_addrs
                    .retain(|addr| multiaddr_matches_peer_id(addr, &peer_id));

                // go's `filterAddrs(addrs, c.RemoteMultiaddr())`
                // (`p2p/protocol/identify/id.go:809`): the address a peer
                // advertises is believed only after it is checked against the
                // connection's remote address. A public peer is not told our
                // private or loopback addresses, and a LAN peer is not told our
                // loopback ones. This runs before anything here records the
                // addresses, which is the equivalent of go calling it before
                // `Peerstore().AddAddrs`.
                if let Some(remote) = self
                    .connected
                    .get(&peer_id)
                    .and_then(|addrs| addrs.get(&connection_id))
                {
                    info.listen_addrs = filter_addrs(info.listen_addrs, remote);
                }

                let observed = info.observed_addr.clone();
                self.events
                    .push_back(ToSwarm::GenerateEvent(Event::Received {
                        connection_id,
                        peer_id,
                        info: info.clone(),
                    }));

                if let Some(ref mut discovered_peers) = self.discovered_peers.0 {
                    for address in &info.listen_addrs {
                        if discovered_peers.add(peer_id, address.clone()) {
                            self.events.push_back(ToSwarm::NewExternalAddrOfPeer {
                                peer_id,
                                address: address.clone(),
                            });
                        }
                    }
                }

                match self.our_observed_addresses.entry(connection_id) {
                    Entry::Vacant(not_yet_observed) => {
                        not_yet_observed.insert(observed.clone());
                        self.emit_new_external_addr_candidate_event(connection_id, &observed);
                    }
                    Entry::Occupied(already_observed) if already_observed.get() == &observed => {
                        // No-op, we already observed this address.
                    }
                    Entry::Occupied(mut already_observed) => {
                        tracing::info!(
                            old_address=%already_observed.get(),
                            new_address=%observed,
                            "Our observed address on connection {connection_id} changed",
                        );

                        *already_observed.get_mut() = observed.clone();
                        self.emit_new_external_addr_candidate_event(connection_id, &observed);
                    }
                }
            }
            handler::Event::Identification => {
                self.events.push_back(ToSwarm::GenerateEvent(Event::Sent {
                    connection_id,
                    peer_id,
                }));
            }
            handler::Event::IdentificationPushed(info) => {
                self.events.push_back(ToSwarm::GenerateEvent(Event::Pushed {
                    connection_id,
                    peer_id,
                    info,
                }));
            }
            handler::Event::IdentificationError(error) => {
                self.events.push_back(ToSwarm::GenerateEvent(Event::Error {
                    connection_id,
                    peer_id,
                    error,
                }));
            }
        }
    }

    #[tracing::instrument(level = "trace", name = "NetworkBehaviour::poll", skip(self))]
    fn poll(&mut self, _: &mut Context<'_>) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        if let Some(event) = self.events.pop_front() {
            return Poll::Ready(event);
        }

        Poll::Pending
    }

    fn handle_pending_outbound_connection(
        &mut self,
        _connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        _addresses: &[Multiaddr],
        _effective_role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        let Some(peer) = maybe_peer else {
            return Ok(vec![]);
        };

        Ok(self.discovered_peers.get(&peer))
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        let listen_addr_changed = self.listen_addresses.on_swarm_event(&event);
        let external_addr_changed = self.external_addresses.on_swarm_event(&event);

        if listen_addr_changed || external_addr_changed {
            // notify all connected handlers about our changed addresses
            let change_events = self
                .connected
                .iter()
                .flat_map(|(peer, map)| map.keys().map(|id| (*peer, id)))
                .map(|(peer_id, connection_id)| ToSwarm::NotifyHandler {
                    peer_id,
                    handler: NotifyHandler::One(*connection_id),
                    event: InEvent::AddressesChanged(self.all_addresses()),
                })
                .collect::<Vec<_>>();

            self.events.extend(change_events)
        }

        if listen_addr_changed && self.config.push_listen_addr_updates {
            // trigger an identify push for all connected peers
            let push_events = self.connected.keys().map(|peer| ToSwarm::NotifyHandler {
                peer_id: *peer,
                handler: NotifyHandler::Any,
                event: InEvent::Push,
            });

            self.events.extend(push_events);
        }

        match event {
            FromSwarm::ConnectionEstablished(connection_established) => {
                self.on_connection_established(connection_established)
            }
            FromSwarm::ConnectionClosed(ConnectionClosed {
                peer_id,
                connection_id,
                remaining_established,
                ..
            }) => {
                if remaining_established == 0 {
                    self.connected.remove(&peer_id);
                } else if let Some(addrs) = self.connected.get_mut(&peer_id) {
                    addrs.remove(&connection_id);
                }

                self.our_observed_addresses.remove(&connection_id);
            }
            FromSwarm::DialFailure(DialFailure {
                peer_id: Some(peer_id),
                error,
                ..
            }) => {
                if let Some(cache) = self.discovered_peers.0.as_mut() {
                    match error {
                        DialError::Transport(errors) => {
                            for (addr, _error) in errors {
                                cache.remove(&peer_id, addr);
                            }
                        }
                        DialError::WrongPeerId { address, .. }
                        | DialError::LocalPeerId { address } => {
                            cache.remove(&peer_id, address);
                        }
                        _ => (),
                    };
                }
            }
            _ => {}
        }
    }
}

/// Event emitted  by the `Identify` behaviour.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Event {
    /// Identification information has been received from a peer.
    Received {
        /// Identifier of the connection.
        connection_id: ConnectionId,
        /// The peer that has been identified.
        peer_id: PeerId,
        /// The information provided by the peer.
        info: Info,
    },
    /// Identification information of the local node has been sent to a peer in
    /// response to an identification request.
    Sent {
        /// Identifier of the connection.
        connection_id: ConnectionId,
        /// The peer that the information has been sent to.
        peer_id: PeerId,
    },
    /// Identification information of the local node has been actively pushed to
    /// a peer.
    Pushed {
        /// Identifier of the connection.
        connection_id: ConnectionId,
        /// The peer that the information has been sent to.
        peer_id: PeerId,
        /// The full Info struct we pushed to the remote peer. Clients must
        /// do some diff'ing to know what has changed since the last push.
        info: Info,
    },
    /// Error while attempting to identify the remote.
    Error {
        /// Identifier of the connection.
        connection_id: ConnectionId,
        /// The peer with whom the error originated.
        peer_id: PeerId,
        /// The error that occurred.
        error: StreamUpgradeError<UpgradeError>,
    },
}

impl Event {
    pub fn connection_id(&self) -> ConnectionId {
        match self {
            Event::Received { connection_id, .. }
            | Event::Sent { connection_id, .. }
            | Event::Pushed { connection_id, .. }
            | Event::Error { connection_id, .. } => *connection_id,
        }
    }
}

/// If there is a given peer_id in the multiaddr, make sure it is the same as
/// the given peer_id. If there is no peer_id for the peer in the mutiaddr, this returns true.
fn multiaddr_matches_peer_id(addr: &Multiaddr, peer_id: &PeerId) -> bool {
    let last_component = addr.iter().last();
    if let Some(multiaddr::Protocol::P2p(multi_addr_peer_id)) = last_component {
        return multi_addr_peer_id == *peer_id;
    }
    true
}

struct PeerCache(Option<PeerAddresses>);

impl PeerCache {
    fn disabled() -> Self {
        Self(None)
    }

    fn enabled(size: NonZeroUsize) -> Self {
        Self(Some(PeerAddresses::new(size)))
    }

    fn get(&mut self, peer: &PeerId) -> Vec<Multiaddr> {
        if let Some(cache) = self.0.as_mut() {
            cache.get(peer).collect()
        } else {
            Vec::new()
        }
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum KeyType {
    PublicKey(PublicKey),
    Keypair {
        keypair: Keypair,
        public_key: PublicKey,
    },
}
impl From<PublicKey> for KeyType {
    fn from(value: PublicKey) -> Self {
        Self::PublicKey(value)
    }
}
impl From<&Keypair> for KeyType {
    fn from(value: &Keypair) -> Self {
        Self::Keypair {
            public_key: value.public(),
            keypair: value.clone(),
        }
    }
}
impl KeyType {
    pub(crate) fn public_key(&self) -> &PublicKey {
        match &self {
            KeyType::PublicKey(pubkey) => pubkey,
            KeyType::Keypair { public_key, .. } => public_key,
        }
    }
}

#[cfg(test)]
mod tests {
    use libp2p_swarm::behaviour::ListenAddresses;

    use super::*;

    #[test]
    fn check_multiaddr_matches_peer_id() {
        let peer_id = PeerId::random();
        let other_peer_id = PeerId::random();
        let mut addr: Multiaddr = "/ip4/147.75.69.143/tcp/4001"
            .parse()
            .expect("failed to parse multiaddr");

        let addr_without_peer_id: Multiaddr = addr.clone();
        let mut addr_with_other_peer_id = addr.clone();

        addr.push(multiaddr::Protocol::P2p(peer_id));
        addr_with_other_peer_id.push(multiaddr::Protocol::P2p(other_peer_id));

        assert!(multiaddr_matches_peer_id(&addr, &peer_id));
        assert!(!multiaddr_matches_peer_id(
            &addr_with_other_peer_id,
            &peer_id
        ));
        assert!(multiaddr_matches_peer_id(&addr_without_peer_id, &peer_id));
    }

    #[test]
    fn test_extract_port() {
        // TCP and UDP addresses
        let tcp_addr: Multiaddr = "/ip4/127.0.0.1/tcp/8080".parse().unwrap();
        assert_eq!(extract_port(&tcp_addr), Some(Protocol::Tcp(8080)));

        let udp_addr: Multiaddr = "/ip4/127.0.0.1/udp/9090".parse().unwrap();
        assert_eq!(extract_port(&udp_addr), Some(Protocol::Udp(9090)));

        // Addresses without ports
        let no_port_addr: Multiaddr = "/ip4/127.0.0.1".parse().unwrap();
        assert_eq!(extract_port(&no_port_addr), None);
    }

    #[test]
    fn test_observed_port_matches_listening_port() {
        use libp2p_swarm::behaviour::FromSwarm;

        let mut listen_addresses = ListenAddresses::default();

        // Add listening addresses
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/8080".parse().unwrap();
        listen_addresses.on_swarm_event(&FromSwarm::NewListenAddr(
            libp2p_swarm::behaviour::NewListenAddr {
                listener_id: libp2p_core::transport::ListenerId::next(),
                addr: &listen_addr,
            },
        ));

        // Test matching port
        let observed_match: Multiaddr = "/ip4/192.168.1.100/tcp/8080".parse().unwrap();
        assert!(observed_port_matches_listening_port(
            &observed_match,
            &listen_addresses
        ));

        // Test non-matching port
        let observed_no_match: Multiaddr = "/ip4/192.168.1.100/tcp/8888".parse().unwrap();
        assert!(!observed_port_matches_listening_port(
            &observed_no_match,
            &listen_addresses
        ));

        // Test with no listening addresses
        let empty_listen_addresses = ListenAddresses::default();
        assert!(!observed_port_matches_listening_port(
            &observed_match,
            &empty_listen_addresses
        ));
    }

    #[test]
    fn test_address_translation_when_port_matches() {
        use libp2p_identity::Keypair;
        use libp2p_swarm::behaviour::FromSwarm;

        // Create a behavior with some listening addresses
        let keypair = Keypair::generate_ed25519();
        let config = Config::new("test/1.0.0".to_string(), keypair.public());
        let mut behaviour = Behaviour::new(config);

        // Add a listening address
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/8080".parse().unwrap();
        behaviour
            .listen_addresses
            .on_swarm_event(&FromSwarm::NewListenAddr(
                libp2p_swarm::behaviour::NewListenAddr {
                    listener_id: libp2p_core::transport::ListenerId::next(),
                    addr: &listen_addr,
                },
            ));

        // Clear any existing events
        behaviour.events.clear();

        // Test case: observed address has matching port (port reuse worked)
        let observed_matching: Multiaddr = "/ip4/203.0.113.1/tcp/8080".parse().unwrap();
        behaviour.emit_new_external_addr_candidate_event(
            libp2p_swarm::ConnectionId::new_unchecked(1),
            &observed_matching,
        );

        // Should emit the original observed address without translation
        assert_eq!(behaviour.events.len(), 1);
        if let ToSwarm::NewExternalAddrCandidate(addr) = &behaviour.events[0] {
            assert_eq!(addr, &observed_matching);
        } else {
            panic!("Expected NewExternalAddrCandidate event");
        }
    }

    #[test]
    fn test_address_translation_when_port_differs() {
        use libp2p_identity::Keypair;
        use libp2p_swarm::behaviour::FromSwarm;

        // Create a behavior with some listening addresses
        let keypair = Keypair::generate_ed25519();
        let config = Config::new("test/1.0.0".to_string(), keypair.public());
        let mut behaviour = Behaviour::new(config);

        // Add a listening address
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/8080".parse().unwrap();
        behaviour
            .listen_addresses
            .on_swarm_event(&FromSwarm::NewListenAddr(
                libp2p_swarm::behaviour::NewListenAddr {
                    listener_id: libp2p_core::transport::ListenerId::next(),
                    addr: &listen_addr,
                },
            ));

        // Clear any existing events
        behaviour.events.clear();

        // Test case: observed address has different port (ephemeral port used)
        let observed_different: Multiaddr = "/ip4/203.0.113.1/tcp/54321".parse().unwrap();
        behaviour.emit_new_external_addr_candidate_event(
            libp2p_swarm::ConnectionId::new_unchecked(1),
            &observed_different,
        );

        // Should emit translated address(es) using the listening port
        assert!(!behaviour.events.is_empty());

        // Find the translated address
        let mut found_translated = false;
        for event in &behaviour.events {
            if let ToSwarm::NewExternalAddrCandidate(addr) = event {
                // The translated address should have the same IP as observed but port from listener
                if addr.to_string().contains("203.0.113.1") && addr.to_string().contains("tcp/8080")
                {
                    found_translated = true;
                    break;
                }
            }
        }
        assert!(
            found_translated,
            "Should have found a translated address with listening port"
        );
    }

    #[test]
    fn test_no_listening_addresses() {
        use libp2p_identity::Keypair;

        // Create a behavior with no listening addresses
        let keypair = Keypair::generate_ed25519();
        let config = Config::new("test/1.0.0".to_string(), keypair.public());
        let mut behaviour = Behaviour::new(config);

        // Clear any existing events
        behaviour.events.clear();

        // Test with any observed address
        let observed: Multiaddr = "/ip4/203.0.113.1/tcp/54321".parse().unwrap();
        behaviour.emit_new_external_addr_candidate_event(
            libp2p_swarm::ConnectionId::new_unchecked(1),
            &observed,
        );

        // Should emit the original observed address since no listening addresses to match
        assert_eq!(behaviour.events.len(), 1);
        if let ToSwarm::NewExternalAddrCandidate(addr) = &behaviour.events[0] {
            assert_eq!(addr, &observed);
        } else {
            panic!("Expected NewExternalAddrCandidate event");
        }
    }

    // -----------------------------------------------------------------------
    // go's loopback handling for identify addresses.
    //
    // Two rules, both from `go-libp2p/p2p/protocol/identify/id.go`:
    //   - what we advertise on a connection depends on whether that connection
    //     is loopback (`:652-659`), and
    //   - what we believe from a peer depends on how we reached it
    //     (`filterAddrs`, `:1084-1095`).
    // -----------------------------------------------------------------------

    fn addr(s: &str) -> Multiaddr {
        s.parse().expect("valid multiaddr")
    }

    #[test]
    fn is_ip_loopback_matches_go() {
        // `manet.IsIPLoopback`
        assert!(is_ip_loopback(&addr("/ip4/127.0.0.1/tcp/4001")));
        assert!(is_ip_loopback(&addr("/ip4/127.255.0.9/tcp/4001")));
        assert!(is_ip_loopback(&addr("/ip6/::1/tcp/4001")));
        // The IPv4-mapped form, which go unwraps through `net.IP.To4`.
        assert!(is_ip_loopback(&addr("/ip6/::ffff:127.0.0.1/tcp/4001")));
        // A zone is skipped, not treated as the address.
        assert!(is_ip_loopback(&addr("/ip6zone/eth0/ip6/::1/tcp/4001")));

        assert!(!is_ip_loopback(&addr("/ip4/192.168.1.1/tcp/4001")));
        assert!(!is_ip_loopback(&addr("/ip6/::2/tcp/4001")));
        assert!(!is_ip_loopback(&addr("/p2p-circuit")));
    }

    #[test]
    fn is_private_addr_matches_go() {
        // `manet.IsPrivateAddr`: localhost, RFC 1918, CGNAT, link-local, ULA.
        for s in [
            "/ip4/127.0.0.1/tcp/1",
            "/ip4/10.1.2.3/tcp/1",
            "/ip4/172.16.5.4/tcp/1",
            "/ip4/192.168.0.10/tcp/1",
            "/ip4/100.64.7.7/tcp/1",
            "/ip4/169.254.1.1/tcp/1",
            "/ip6/::1/tcp/1",
            "/ip6/fc00::1/tcp/1",
            "/ip6/fe80::1/tcp/1",
        ] {
            assert!(is_private_addr(&addr(s)), "{s} should be private");
        }
        // `.localhost` is the one DNS name go counts private (`private.go:189`).
        assert!(is_private_addr(&addr("/dns4/foo.localhost/tcp/1")));
        // Private-use but *not* loopback-resolving names are dialable.
        assert!(!is_private_addr(&addr("/dns4/foo.local/tcp/1")));
        assert!(!is_private_addr(&addr("/ip4/8.8.8.8/tcp/1")));
    }

    #[test]
    fn is_public_addr_matches_go() {
        assert!(is_public_addr(&addr("/ip4/8.8.8.8/tcp/1")));
        assert!(is_public_addr(&addr("/ip4/1.1.1.1/udp/1/quic-v1")));
        assert!(is_public_addr(&addr("/ip6/2606:4700::1111/tcp/1")));
        // The RFC 6052 NAT64 prefix counts as public in go (`private.go:135-142`).
        assert!(is_public_addr(&addr("/ip6/64:ff9b::808:808/tcp/1")));
        // A DNS name without a special-use suffix.
        assert!(is_public_addr(&addr("/dns4/example.com/tcp/1")));

        for s in [
            // private
            "/ip4/192.168.1.1/tcp/1",
            "/ip6/fe80::1/tcp/1",
            // unroutable by `unroutableCIDR4`
            "/ip4/0.0.0.0/tcp/1",
            "/ip4/198.51.100.7/tcp/1",
            "/ip4/203.0.113.1/tcp/1",
            // documentation prefix in `unroutableCIDR6`
            "/ip6/2001:db8::1/tcp/1",
            // special-use names (`unResolvableDomains` / `privateUseDomains`)
            "/dns4/foo.invalid/tcp/1",
            "/dns4/foo.local/tcp/1",
            "/dns4/foo.test/tcp/1",
            "/dns4/foo.localhost/tcp/1",
        ] {
            assert!(!is_public_addr(&addr(s)), "{s} should not be public");
        }

        // A leading non-IP, non-DNS component ends the walk with `false`:
        // go's `ForEach` callback returns `false` for it and iteration stops
        // (`private.go:118-165`).
        assert!(!is_public_addr(&addr("/p2p-circuit/ip4/8.8.8.8/tcp/1")));
    }

    #[test]
    fn filter_addrs_matches_go() {
        let loopback = addr("/ip4/127.0.0.1/tcp/4001");
        let lan = addr("/ip4/192.168.1.5/tcp/4001");
        let public = addr("/ip4/8.8.8.8/tcp/4001");
        let all = vec![loopback.clone(), lan.clone(), public.clone()];

        // A loopback peer can reach all three: nothing is filtered.
        assert_eq!(
            filter_addrs(all.clone(), &addr("/ip4/127.0.0.1/tcp/5000")),
            all
        );

        // A LAN peer is spared our loopback address, which it cannot dial.
        assert_eq!(
            filter_addrs(all.clone(), &addr("/ip4/192.168.1.9/tcp/5000")),
            vec![lan.clone(), public.clone()]
        );

        // A public peer is told only the public address.
        assert_eq!(
            filter_addrs(all.clone(), &addr("/ip4/8.8.4.4/tcp/5000")),
            vec![public]
        );

        // None of the three (e.g. a discarded prefix): go returns the set
        // unchanged rather than guessing (`id.go:1092-1094`).
        let relayed = addr("/p2p-circuit");
        assert_eq!(filter_addrs(all.clone(), &relayed), all);
    }

    #[test]
    fn advertised_listen_addrs_matches_go() {
        let addrs: HashSet<Multiaddr> = HashSet::from_iter([
            addr("/ip4/127.0.0.1/tcp/4001"),
            addr("/ip4/192.168.1.5/tcp/4001"),
            addr("/ip4/8.8.8.8/tcp/4001"),
        ]);

        // looped back: the full set goes out, which keeps local test networks
        // and a same-host pair working.
        let via_loopback = advertised_listen_addrs(&addrs, true);
        assert_eq!(via_loopback.len(), 3);

        // Plain connection: the loopback address is withheld.
        let mut plain = advertised_listen_addrs(&addrs, false);
        plain.sort();
        let mut expected = vec![addr("/ip4/192.168.1.5/tcp/4001"), addr("/ip4/8.8.8.8/tcp/4001")];
        expected.sort();
        assert_eq!(plain, expected);
    }
}
