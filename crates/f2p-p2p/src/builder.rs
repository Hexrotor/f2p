//! Node builder: identity, listen addresses, transports, DHT, relay, AutoNAT
//! and connection management.

mod build;
mod dht;
#[cfg(test)]
mod tests;

use std::time::Duration;

pub use dht::DhtConfig;
pub(crate) use dht::{DEFAULT_BUCKET_SIZE, DEFAULT_CONCURRENCY};
use dht::{DEFAULT_RESILIENCY, nonzero_or};

use libp2p::{
    Multiaddr, PeerId, SwarmBuilder, identify,
    identity::Keypair,
    kad::{self, store::MemoryStore},
};
use tokio::sync::{mpsc, watch};

use crate::{
    behaviour::{Behaviour, relay_server_config, relay_server_disabled},
    connmgr::ConnLimits,
    dht::refresh::liveness_threshold_for,
    error::{Error, Result},
    node,
};

/// Transforms the dialable address set before it is advertised.
pub(crate) type AddrsFactory =
    std::sync::Arc<dyn Fn(Vec<Multiaddr>) -> Vec<Multiaddr> + Send + Sync>;

/// `(tx, rx)` transport byte deltas, shared by the yamux and QUIC transports.
pub(crate) type TrafficSink = std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Builder for [`crate::Node`].
pub struct NodeBuilder {
    keypair: Keypair,
    listen_addrs: Vec<Multiaddr>,
    dial_timeout: Duration,
    /// Connection-manager watermarks. `None` disables trimming.
    conn_low: Option<usize>,
    conn_high: Option<usize>,
    conn_grace: Duration,
    /// The manager trims at most once per period. Defaults to 10 s.
    conn_silence: Duration,
    /// Run a circuit-relay v2 service for other peers.
    relay_server: bool,
    /// An operator-declared address that is reachable from outside, e.g. a
    /// port-forwarded public IP that differs from the bound wildcard address.
    external_addrs: Vec<Multiaddr>,
    /// Transforms the dialable address set before it is advertised.
    addrs_factory: Option<AddrsFactory>,
    /// Whether the node counts transport bytes for [`crate::Node::bandwidth`].
    bandwidth: bool,
    /// Whether identify pushes address updates. Default `true`.
    identify_push: bool,
    /// The agent string identify advertises. `None` keeps identify's own
    /// default.
    agent_version: Option<String>,
    /// Extension: AutoNATv2 probing cadence.
    autonat_v2_timing: crate::AutoNatV2Timing,
    /// DHT tuning.
    dht: DhtConfig,
    /// AutoRelay configuration. `None` means the node never looks for relays.
    autorelay: Option<crate::autorelay::Config>,
    /// Whether DCUtR hole punching is enabled.
    hole_punching: bool,
    /// Answer other peers' dial requests on `/libp2p/autonat/1.0.0`.
    nat_service: bool,
    /// Ask the gateway to forward our listen ports.
    nat_port_map: bool,
    /// The v2 dial-request/dial-back protocol plus the address reachability
    /// tracker that feeds `host_addrs()`.
    autonat_v2: bool,
    /// The resource manager. `None` builds the default
    /// `NewResourceManager(NewFixedLimiter(DefaultLimits.AutoScale()))`.
    rcmgr: Option<crate::rcmgr::ResourceManager>,
}

impl Default for NodeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeBuilder {
    pub fn new() -> Self {
        Self {
            keypair: Keypair::generate_ed25519(),
            listen_addrs: Vec::new(),
            dial_timeout: Duration::from_secs(5),
            // Trimming is on by default: a node built with no options trims
            // down to 160 connections once it exceeds 192. rust-libp2p has no
            // default cap at all — the swarm will open as many connections as
            // peers ask for — so the node applies its own default.
            conn_low: Some(160),
            conn_high: Some(192),
            conn_grace: Duration::from_secs(60),
            conn_silence: Duration::from_secs(10),
            relay_server: false,
            external_addrs: Vec::new(),
            addrs_factory: None,
            bandwidth: false,
            identify_push: true,
            agent_version: None,
            autonat_v2_timing: crate::AutoNatV2Timing::default(),
            dht: DhtConfig::default(),
            autorelay: None,
            hole_punching: false,
            nat_service: false,
            nat_port_map: false,
            autonat_v2: false,
            rcmgr: None,
        }
    }

    /// Run a circuit-relay v2 service for other peers.
    ///
    /// A node behind NAT reserves a slot on a relay and then advertises
    /// `/p2p-circuit` addresses, which is the only way another peer can reach
    /// it before hole punching succeeds.
    pub fn enable_relay_server(mut self) -> Self {
        self.relay_server = true;
        self
    }

    /// DHT configuration.
    ///
    /// Use [`DhtConfig::public`] for the IPFS DHT and [`DhtConfig::private`]
    /// for a self-hosted network, or build one field by field.
    pub fn dht_config(mut self, cfg: DhtConfig) -> Self {
        self.dht = cfg;
        self
    }

    /// An address the operator declares reachable from outside, e.g. a
    /// port-forwarded public IP that differs from the bound wildcard address.
    ///
    /// A declared address is both advertised and confirmed:
    /// `Swarm::add_external_address` marks it as an external address, which is
    /// what makes `enable_relay_server()` take effect. It is stronger than a
    /// factory-supplied address, which would only be advertised and would
    /// still need AutoNAT to confirm reachability.
    pub fn external_address(mut self, addr: impl Into<Multiaddr>) -> Self {
        self.external_addrs.push(addr.into());
        self
    }
    /// [`NodeBuilder::external_address`] from a string, e.g.
    /// `"/ip4/203.0.113.7/tcp/4001"`.
    pub fn external_address_str(mut self, addr: &str) -> Result<Self> {
        let parsed = addr
            .parse::<Multiaddr>()
            .map_err(|e| Error::InvalidMultiaddr(e.to_string()))?;
        self.external_addrs.push(parsed);
        Ok(self)
    }

    /// Transform the dialable address set before it is advertised.
    ///
    /// The input is the set `host_addrs()` would otherwise return: listeners
    /// resolved through the interfaces, NAT mappings, confirmed/relay
    /// addresses, and `external_address` when one was declared (it replaces
    /// the base set). The output is what `host_addrs()` returns and what
    /// identify advertises, including the signed peer record.
    ///
    /// Filtering is the common use, e.g.
    /// `|addrs| addrs.into_iter().filter(|a| !is_ipv6(a)).collect()`; the
    /// factory may also rewrite or append addresses.
    pub fn addrs_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(Vec<Multiaddr>) -> Vec<Multiaddr> + Send + Sync + 'static,
    {
        self.addrs_factory = Some(std::sync::Arc::new(factory));
        self
    }

    /// Count transport bytes for [`crate::Node::bandwidth`].
    ///
    /// Off by default. When enabled, every yamux socket read/write and every
    /// QUIC connection's UDP counters feed one node-scoped total. A per-peer
    /// view is not available because the muxers are created outside the swarm,
    /// where peer and protocol are known.
    pub fn enable_bandwidth_reporting(mut self) -> Self {
        self.bandwidth = true;
        self
    }

    /// Extension: whether identify pushes address updates to connected peers.
    ///
    /// Default `true`: when the local address set changes, connected peers are
    /// told without waiting for the next identify exchange. Disabling only
    /// stops the push traffic — identify responses still carry the current
    /// addresses — and is useful on a host whose address set is stable.
    pub fn push_listen_addr_updates(mut self, enabled: bool) -> Self {
        self.identify_push = enabled;
        self
    }

    /// The agent string this node reports through identify.
    ///
    /// Unset by default, which keeps identify's own `rust-libp2p/<version>`.
    /// Applications interoperating with an existing deployment should set this
    /// to the same string that deployment uses, so peers see an unchanged
    /// agent.
    pub fn agent_version(mut self, version: impl Into<String>) -> Self {
        self.agent_version = Some(version.into());
        self
    }

    /// Extension: AutoNATv2's local probing cadence.
    ///
    /// The defaults are 5 min refresh, 10 min recent-probe hold and 60 min
    /// high-confidence probe. Changing them only changes when this node probes
    /// its own addresses; the wire protocol is untouched.
    pub fn autonat_v2_timing(mut self, timing: crate::AutoNatV2Timing) -> Self {
        self.autonat_v2_timing = timing.sanitized();
        self
    }

    /// Enable AutoRelay with the given configuration.
    ///
    /// AutoRelay keeps a few circuit-relay reservations so the node stays
    /// reachable from behind NAT. Explicit relay seeds (as added through
    /// [`crate::Node::add_relay_seed`]) are offered first; otherwise candidates
    /// are discovered from connected peers and the DHT.
    pub fn enable_autorelay(mut self, cfg: crate::AutoRelayConfig) -> Self {
        self.autorelay = Some(cfg);
        self
    }

    /// Enable DCUtR hole punching.
    ///
    /// **Off by default**: only an explicit call enables it. When enabled, the
    /// dcutr service registers `/libp2p/dcutr` only after a public, non-relayed
    /// address is known.
    pub fn hole_punching(mut self, enabled: bool) -> Self {
        self.hole_punching = enabled;
        self
    }

    /// Enable the AutoNAT service.
    ///
    /// Registers `/libp2p/autonat/1.0.0` on the main host and runs the AutoNAT
    /// service handler, which dials a requesting peer back from a **separate**
    /// swarm with a throwaway identity.
    ///
    /// The handler is registered at construction and then follows
    /// reachability: `Private` unregisters it, `Public`/`Unknown` register it
    /// again.
    pub fn enable_nat_service(mut self) -> Self {
        self.nat_service = true;
        self
    }

    /// Enable NAT port mapping.
    ///
    /// Discovery races UPnP and NAT-PMP, prefers the device that matches the
    /// default gateway, and then mirrors the listen set into the gateway's
    /// port-forward table. Mappings are renewed every 20 s and the external IP
    /// is re-read every 15 s; the external address a mapping yields is added
    /// to the swarm's confirmed external addresses and therefore appears in
    /// `host_addrs()`.
    ///
    /// There is no PCP backend: a PCP reply is recognised only in order to
    /// reject it.
    pub fn nat_port_map(mut self) -> Self {
        self.nat_port_map = true;
        self
    }

    /// Enable AutoNATv2: serve `/libp2p/autonat/2/dial-request` from a
    /// **separate** dial-back swarm and run the address reachability tracker
    /// that decides which of our addresses are reachable.
    pub fn enable_autonat_v2(mut self) -> Self {
        self.autonat_v2 = true;
        self
    }

    /// At most one trim per period.
    pub fn connection_silence(mut self, d: Duration) -> Self {
        self.conn_silence = d;
        self
    }

    /// Set the connection-manager watermarks and grace period.
    ///
    /// The defaults are `low = 160`, `high = 192`, a 1-minute grace period and
    /// a 10-second silence period. Connections above `high` are trimmed down to
    /// `low`, ordered by `compare_for_trim`: lowest tag value first, then idle
    /// before busy, then inbound before outbound.
    ///
    /// Passing `0` for either watermark disables trimming.
    pub fn connection_manager(mut self, low: usize, high: usize, grace: Duration) -> Self {
        self.conn_low = Some(low);
        self.conn_high = Some(high);
        self.conn_grace = grace;
        self
    }

    pub fn identity(mut self, keypair: Keypair) -> Self {
        self.keypair = keypair;
        self
    }

    /// Install a custom resource manager. Without one the node installs
    /// `NewResourceManager(NewFixedLimiter(DefaultLimits.AutoScale()))`.
    pub fn resource_manager(mut self, rm: crate::rcmgr::ResourceManager) -> Self {
        self.rcmgr = Some(rm);
        self
    }

    pub fn listen(mut self, addr: impl Into<Multiaddr>) -> Self {
        self.listen_addrs.push(addr.into());
        self
    }

    /// Add a listen address from a string, e.g. `"/ip4/0.0.0.0/tcp/0"`.
    pub fn listen_str(mut self, addr: &str) -> Result<Self> {
        let parsed = addr
            .parse::<Multiaddr>()
            .map_err(|e| Error::InvalidMultiaddr(e.to_string()))?;
        self.listen_addrs.push(parsed);
        Ok(self)
    }

    pub fn dial_timeout(mut self, d: Duration) -> Self {
        self.dial_timeout = d;
        self
    }
}
