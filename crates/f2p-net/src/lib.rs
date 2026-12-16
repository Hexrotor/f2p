//! Host construction.
//!
//! The transport stack, discovery settings and connection limits are fixed
//! here so every role starts from the same baseline. Anything that appears in
//! the configuration file is applied on top of that baseline.

use std::time::Duration;

use f2p_config::Config;
use f2p_p2p::{AutoRelayConfig, rcmgr::ResourceManager};

const CONNECTION_LOW: usize = 20;
const CONNECTION_HIGH: usize = 40;
const CONNECTION_GRACE: Duration = Duration::from_secs(60);
const AUTORELAY_BOOT_DELAY: Duration = Duration::from_secs(10);
const AUTORELAY_MIN_INTERVAL: Duration = Duration::from_secs(30);
const AUTORELAY_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const AUTORELAY_DESIRED: usize = 3;
const AUTORELAY_MIN_CANDIDATES: usize = 1;
/// Public-DHT maintenance profile. A 30-minute refresh with the CPL walk
/// capped at CPL 7 limits idle routing-table traffic; the self-query still
/// runs on every pass, so the node remains discoverable. Private-prefix hosts
/// use `DhtConfig::private` instead.
const PUBLIC_DHT_REFRESH: Duration = Duration::from_secs(30 * 60);
const PUBLIC_DHT_REFRESH_CPL: usize = 7;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] f2p_config::Error),

    #[error(transparent)]
    Host(#[from] f2p_p2p::Error),
}

pub use f2p_p2p::{
    ConnInfo, DhtConfig, Error as P2pError, InboundStream, InboundStreams, Node, PeerInfo,
    RelayPolicy, Stream, short_peer_id,
};
pub use libp2p::PeerId;
pub use multiaddr::{Multiaddr, Protocol};

pub type Result<T> = std::result::Result<T, Error>;

/// Formats a multiaddr for logs, shortening every embedded peer ID.
pub fn short_multiaddr(addr: &Multiaddr) -> String {
    let mut out = String::new();
    for protocol in addr.iter() {
        match protocol {
            Protocol::P2p(peer) => {
                out.push_str("/p2p/");
                out.push_str(&short_peer_id(&peer));
            }
            other => out.push_str(&other.to_string()),
        }
    }
    out
}

/// Formats a list of multiaddrs for logs with shortened peer IDs.
pub fn short_multiaddrs(addrs: &[Multiaddr]) -> Vec<String> {
    addrs.iter().map(short_multiaddr).collect()
}

/// Discovery settings for a host. The default uses the public DHT with a
/// maintenance profile tuned for low idle traffic. Test harnesses can supply
/// isolated bootstrap peers and a local DHT namespace.
#[derive(Clone)]
pub struct HostOptions {
    pub bootstrap: Vec<PeerInfo>,
    pub dht: DhtConfig,
}

impl Default for HostOptions {
    fn default() -> Self {
        let mut dht = DhtConfig::public();
        dht.refresh_interval = PUBLIC_DHT_REFRESH;
        dht.refresh_cpl_limit = PUBLIC_DHT_REFRESH_CPL;
        Self {
            bootstrap: f2p_p2p::default_bootstrap_peers(),
            dht,
        }
    }
}

/// Builds and starts a host for the role selected by `is_server`.
///
/// Bootstrap peers are added to the peerstore and the DHT bootstrap is kicked
/// off, but the function does not wait for the routing table to fill.
pub async fn build(config: &Config) -> Result<Node> {
    build_with(config, &HostOptions::default()).await
}

pub async fn build_with(config: &Config, options: &HostOptions) -> Result<Node> {
    Ok(build_inner(config, options, true).await?.0)
}

/// Build a host without opening its configured listeners yet, returning the
/// addresses to pass to [`Node::listen_on`] once stream handlers are installed.
pub async fn build_with_deferred_listen(
    config: &Config,
    options: &HostOptions,
) -> Result<(Node, Vec<Multiaddr>)> {
    build_inner(config, options, false).await
}

async fn build_inner(
    config: &Config,
    options: &HostOptions,
    listen: bool,
) -> Result<(Node, Vec<Multiaddr>)> {
    let keypair = config.identity_keypair()?;
    let (listen_addrs, skipped) = usable_listen_addrs(&config.common.listen);
    for skipped in &skipped {
        match skipped {
            SkippedListen::Invalid { raw, error } => {
                tracing::warn!(address = %raw, %error, "Invalid listen address");
            }
            SkippedListen::Unsupported { raw } => {
                tracing::warn!(address = %raw, "listen address uses an unsupported transport");
            }
        }
    }

    #[cfg(debug_assertions)]
    let test_disable_dcutr =
        std::env::var("F2P_TEST_DISABLE_DCUTR").is_ok_and(|value| value == "1");
    #[cfg(not(debug_assertions))]
    let test_disable_dcutr = false;
    #[cfg(debug_assertions)]
    if test_disable_dcutr {
        tracing::warn!("F2P_TEST_DISABLE_DCUTR: libp2p DCUtR disabled");
    }

    let mut builder = Node::builder()
        .identity(keypair)
        .agent_version(f2p_proto::USER_AGENT)
        .connection_manager(CONNECTION_LOW, CONNECTION_HIGH, CONNECTION_GRACE)
        .resource_manager(ResourceManager::new())
        .enable_autonat_v2()
        .enable_nat_service()
        .nat_port_map()
        .hole_punching(!test_disable_dcutr)
        .dht_config(options.dht.clone());

    tracing::info!(
        low = CONNECTION_LOW,
        high = CONNECTION_HIGH,
        "Connection manager enabled"
    );
    tracing::info!("Resource manager enabled (auto-scaled limits)");

    // The server keeps circuits reserved so clients that cannot reach it
    // directly still have a signaling path. The client does not reserve any.
    if config.is_server {
        builder = builder.enable_autorelay(auto_relay_config());
    }

    for address in listen_addrs.iter() {
        if listen {
            builder = builder.listen(address.clone());
        }
    }

    let node = builder.build().await?;
    for peer in &options.bootstrap {
        node.add_address(peer).await?;
    }
    node.bootstrap().await?;
    Ok((node, listen_addrs))
}

/// A configured listen entry that could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkippedListen {
    Invalid { raw: String, error: String },
    Unsupported { raw: String },
}

/// Parses configured listen addresses and drops transports this build does
/// not provide. Invalid strings and unsupported transports are returned in the
/// second value so the caller can report them.
pub fn usable_listen_addrs(configured: &[String]) -> (Vec<Multiaddr>, Vec<SkippedListen>) {
    let mut usable = Vec::new();
    let mut skipped = Vec::new();
    for raw in configured {
        let address = match raw.parse::<Multiaddr>() {
            Ok(address) => address,
            Err(error) => {
                skipped.push(SkippedListen::Invalid {
                    raw: raw.clone(),
                    error: error.to_string(),
                });
                continue;
            }
        };
        if address.iter().any(is_unsupported_transport) {
            skipped.push(SkippedListen::Unsupported { raw: raw.clone() });
        } else {
            usable.push(address);
        }
    }
    (usable, skipped)
}

fn is_unsupported_transport(protocol: Protocol<'_>) -> bool {
    matches!(
        protocol,
        Protocol::WebRTCDirect
            | Protocol::P2pWebRtcDirect
            | Protocol::WebRTC
            | Protocol::P2pWebRtcStar
            | Protocol::WebTransport
    )
}

fn auto_relay_config() -> AutoRelayConfig {
    let mut config = AutoRelayConfig {
        desired_relays: AUTORELAY_DESIRED,
        boot_delay: AUTORELAY_BOOT_DELAY,
        min_interval: AUTORELAY_MIN_INTERVAL,
        max_candidate_age: AUTORELAY_MAX_AGE,
        ..AutoRelayConfig::default()
    };
    config.set_min_candidates(AUTORELAY_MIN_CANDIDATES);
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_tcp_and_quic_listeners() {
        let configured = vec![
            "/ip4/0.0.0.0/tcp/0".to_string(),
            "/ip4/0.0.0.0/udp/0/quic-v1".to_string(),
            "/ip6/::/udp/0/quic-v1".to_string(),
        ];
        let (usable, skipped) = usable_listen_addrs(&configured);
        assert_eq!(usable.len(), 3);
        assert!(skipped.is_empty());
    }

    #[test]
    fn drops_webrtc_and_webtransport_and_reports_them() {
        let configured = vec![
            "/ip4/0.0.0.0/tcp/0".to_string(),
            "/ip4/0.0.0.0/udp/0/webrtc-direct".to_string(),
            "/ip4/0.0.0.0/udp/0/quic-v1/webtransport".to_string(),
        ];
        let (usable, skipped) = usable_listen_addrs(&configured);
        assert_eq!(usable.len(), 1);
        assert_eq!(skipped.len(), 2);
        assert!(
            skipped
                .iter()
                .all(|entry| matches!(entry, SkippedListen::Unsupported { .. }))
        );
    }

    #[test]
    fn skips_unparsable_entries() {
        let configured = vec![
            "not-a-multiaddr".to_string(),
            "/ip4/127.0.0.1/tcp/0".to_string(),
        ];
        let (usable, skipped) = usable_listen_addrs(&configured);
        assert_eq!(usable.len(), 1);
        match skipped.as_slice() {
            [SkippedListen::Invalid { raw, error }] => {
                assert_eq!(raw, "not-a-multiaddr");
                assert!(!error.is_empty());
            }
            other => panic!("unexpected skipped entries: {other:?}"),
        }
    }

    #[test]
    fn public_dht_profile_caps_idle_refresh_traffic() {
        let options = HostOptions::default();
        assert_eq!(options.dht.refresh_interval, PUBLIC_DHT_REFRESH);
        assert_eq!(options.dht.refresh_cpl_limit, PUBLIC_DHT_REFRESH_CPL);
        assert_eq!(options.dht.bucket_size, 20);
        assert_eq!(options.dht.concurrency, 10);
        assert_eq!(options.dht.resiliency, 3);
        assert!(options.dht.protocol_prefix.is_empty());
        assert!(!options.dht.server_mode && !options.dht.client_mode);

        // The reusable library profile keeps its default cadence and walk cap.
        let library = DhtConfig::public();
        assert_eq!(library.refresh_interval, Duration::from_secs(10 * 60));
        assert_eq!(library.refresh_cpl_limit, 0);
    }

    #[test]
    fn short_peer_id_keeps_the_first_and_last_characters() {
        let peer: PeerId = "12D3KooWQpZc9xjwHbnjQQLX8Ynr64ZEHWk5snUMW8qDjtmLVF9W"
            .parse()
            .unwrap();
        let text = peer.to_string();
        assert_eq!(
            short_peer_id(&peer),
            format!("<peer.ID 12*{}>", &text[text.len() - 6..])
        );
    }

    #[test]
    fn short_multiaddr_shortens_every_peer_id() {
        let relay: PeerId = "12D3KooWQpZc9xjwHbnjQQLX8Ynr64ZEHWk5snUMW8qDjtmLVF9W"
            .parse()
            .unwrap();
        let server: PeerId = "12D3KooWB8vQcyFuL1W3dHEA1QyHGtFSZCRHM5yVNjgUZkmMUY3L"
            .parse()
            .unwrap();
        let address: Multiaddr =
            format!("/ip4/95.216.71.205/tcp/4001/p2p/{relay}/p2p-circuit/p2p/{server}")
                .parse()
                .unwrap();
        let text = short_multiaddr(&address);
        assert_eq!(
            text,
            format!(
                "/ip4/95.216.71.205/tcp/4001/p2p/{}/p2p-circuit/p2p/{}",
                short_peer_id(&relay),
                short_peer_id(&server)
            )
        );
        assert!(!text.contains(&relay.to_string()));
        assert!(!text.contains(&server.to_string()));
        assert_eq!(short_multiaddrs(&[address]), vec![text]);
    }

    #[test]
    fn auto_relay_matches_the_deployment_profile() {
        let config = auto_relay_config();
        assert_eq!(config.desired_relays, 3);
        assert!(config.min_candidates <= 1);
        assert_eq!(config.boot_delay, Duration::from_secs(10));
        assert_eq!(config.min_interval, Duration::from_secs(30));
        assert_eq!(config.max_candidate_age, Duration::from_secs(30 * 60));
    }
}
