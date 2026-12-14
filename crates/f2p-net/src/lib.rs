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
    RelayPolicy, Stream,
};
pub use libp2p::PeerId;
pub use multiaddr::{Multiaddr, Protocol};

pub type Result<T> = std::result::Result<T, Error>;

/// Compact peer ID used in logs and summaries.
pub fn short_peer_id(peer: &PeerId) -> String {
    let text = peer.to_string();
    if text.len() <= 10 {
        format!("<peer.ID {text}>")
    } else if text.is_ascii() {
        format!("<peer.ID {}*{}>", &text[..2], &text[text.len() - 6..])
    } else {
        format!("<peer.ID {text}>")
    }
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
    let keypair = config.identity_keypair()?;
    let (listen_addrs, skipped) = usable_listen_addrs(&config.common.listen);
    for address in &skipped {
        tracing::warn!(address, "listen address uses an unsupported transport");
    }

    let mut builder = Node::builder()
        .identity(keypair)
        .agent_version(f2p_proto::USER_AGENT)
        .connection_manager(CONNECTION_LOW, CONNECTION_HIGH, CONNECTION_GRACE)
        .resource_manager(ResourceManager::new())
        .enable_autonat_v2()
        .enable_nat_service()
        .nat_port_map()
        .hole_punching(true)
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

    for address in listen_addrs {
        builder = builder.listen(address);
    }

    let node = builder.build().await?;
    for peer in &options.bootstrap {
        node.add_address(peer).await?;
    }
    node.bootstrap().await?;
    Ok(node)
}

/// Parses configured listen addresses and drops transports this build does
/// not provide. Invalid strings and unsupported transports are returned in the
/// second value so the caller can report them.
pub fn usable_listen_addrs(configured: &[String]) -> (Vec<Multiaddr>, Vec<String>) {
    let mut usable = Vec::new();
    let mut skipped = Vec::new();
    for raw in configured {
        let Ok(address) = raw.parse::<Multiaddr>() else {
            skipped.push(raw.clone());
            continue;
        };
        if address.iter().any(is_unsupported_transport) {
            skipped.push(raw.clone());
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
    }

    #[test]
    fn skips_unparsable_entries() {
        let configured = vec![
            "not-a-multiaddr".to_string(),
            "/ip4/127.0.0.1/tcp/0".to_string(),
        ];
        let (usable, skipped) = usable_listen_addrs(&configured);
        assert_eq!(usable.len(), 1);
        assert_eq!(skipped, vec!["not-a-multiaddr"]);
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
    fn auto_relay_matches_the_deployment_profile() {
        let config = auto_relay_config();
        assert_eq!(config.desired_relays, 3);
        assert!(config.min_candidates <= 1);
        assert_eq!(config.boot_delay, Duration::from_secs(10));
        assert_eq!(config.min_interval, Duration::from_secs(30));
        assert_eq!(config.max_candidate_age, Duration::from_secs(30 * 60));
    }
}
