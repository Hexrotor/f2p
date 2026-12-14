//! The `build()` step: turn a [`super::NodeBuilder`] into a running [`Node`].

use super::*;

/// QUIC transport settings for this node.
///
/// The keep-alive period is 15 s and the idle timeout 30 s.
/// `libp2p-quic`'s defaults are 5 s and 10 s: three times the keep-alive
/// traffic on an idle connection and an earlier timeout. The remaining knobs
/// already match the intended values (5 s handshake, 256 incoming streams,
/// 10 MB stream window, 15 MB connection window), so only these two are
/// changed.
fn quic_config(mut config: libp2p::quic::Config) -> libp2p::quic::Config {
    config.keep_alive_interval = Duration::from_secs(15);
    config.max_idle_timeout = 30 * 1000;
    config
}

fn tcp_config() -> libp2p::tcp::Config {
    // 30 s keepalive probes detect dead peers; linger 0 closes with a reset
    // instead of waiting in TIME_WAIT.
    libp2p::tcp::Config::default()
        .keepalive(Some(Duration::from_secs(30)))
        .linger(Some(Duration::ZERO))
}

impl NodeBuilder {
    pub async fn build(mut self) -> Result<crate::node_handle::Node> {
        let local_peer_id = PeerId::from(self.keypair.public());
        let local_public_key = self.keypair.public();
        // The AutoNAT service's enable/disable control channel. Created before
        // the actor starts so the actor can hold the sender; the receiver goes
        // to the service task below.
        let (nat_enabled_tx, nat_enabled_rx) = mpsc::channel(8);
        // Move the DHT settings out before the closure below borrows `self`.
        let dht = self.dht.clone();
        // A zero means "option not passed": resolved once here so the
        // behaviour closure and the actor's `Maintenance` see the same α and K.
        let concurrency = nonzero_or(dht.concurrency, DEFAULT_CONCURRENCY);
        let bucket_size = nonzero_or(dht.bucket_size, DEFAULT_BUCKET_SIZE);
        let resiliency = nonzero_or(dht.resiliency, DEFAULT_RESILIENCY);
        let hole_punching = self.hole_punching;
        let server_mode = dht.server_mode;
        let client_mode = dht.client_mode;
        let refresh_interval = dht.refresh_interval;
        let fix_low_peers_interval = dht.effective_fix_low_peers_interval();
        let identify_push = self.identify_push;
        let agent_version = self.agent_version.clone();
        let rcmgr = self.rcmgr.take();

        // The swarm builder consumes the identity; keep a clone so `Node::sign`
        // can speak for the host without exposing the private key.
        let identity = self.keypair.clone();
        let traffic_counters = self
            .bandwidth
            .then(|| std::sync::Arc::new(crate::traffic::TrafficCounters::default()));
        let traffic_sink = traffic_counters.as_ref().map(|c| c.sink());
        let mut yamux_config = libp2p::yamux::Config::default();
        yamux_config.set_traffic_sink(traffic_sink.clone());
        let relay_yamux_config = yamux_config.clone();
        let quic_sink = traffic_sink;
        let mut swarm = SwarmBuilder::with_existing_identity(self.keypair)
            .with_tokio()
            .with_tcp(
                tcp_config(),
                (libp2p::tls::Config::new, libp2p::noise::Config::new),
                move || yamux_config.clone(),
            )
            .map_err(|e| Error::Transport(crate::redact_peer_addrs(&e.to_string())))?
            .with_quic_config(move |config| {
                let mut config = quic_config(config);
                config.set_traffic_sink(quic_sink);
                config
            })
            .with_dns()
            .map_err(|e| Error::Transport(crate::redact_peer_addrs(&e.to_string())))?
            .with_relay_client(
                (libp2p::tls::Config::new, libp2p::noise::Config::new),
                move || relay_yamux_config.clone(),
            )
            .map_err(|e| Error::Transport(crate::redact_peer_addrs(&e.to_string())))?
            .with_behaviour(|_key, relay_client| {
                let dht = &dht;
                let protocol = libp2p::swarm::StreamProtocol::try_from_owned(dht.protocol_name())
                    .expect("DHT protocol name must start with '/'");
                let mut kad_cfg = kad::Config::new(protocol);
                // Lookup concurrency (α).
                //
                // A zero means "option not passed": α, K and β are filled with
                // defaults before any user option runs, so a zero value can
                // never reach the routing table. Substituting the default here
                // keeps that guarantee for this struct's fields, which are
                // plain `usize`s and can hold 0. The values are resolved once
                // before the closure, so the actor's `Maintenance` gets the
                // same numbers.
                kad_cfg.set_parallelism(concurrency);
                // Kademlia bucket size (K).
                kad_cfg.set_kbucket_size(bucket_size);
                // Lookup resiliency (β). A lookup stops once the β closest
                // live peers have answered; rust's default waits for all k
                // successful responses instead.
                kad_cfg.set_resiliency(resiliency);
                kad_cfg.set_query_timeout(Duration::from_secs(60));
                // There is no whole-table periodic bootstrap. Maintenance is
                // `fixLowPeers` every 2 minutes — which does nothing at all
                // while the table holds more than the minimum refresh threshold
                // (10) peers — plus a refresh pass that walks only the CPL
                // buckets that are actually stale.
                //
                // rust's default is a full bootstrap of every bucket every 5
                // minutes. On the public DHT that is a constant stream of
                // FIND_NODE to peers the table already covers. Disable it and
                // let the actor run the cheaper model instead, which is both
                // quieter and avoids redundant traffic.
                kad_cfg.set_periodic_bootstrap_interval(None);
                kad_cfg.set_automatic_bootstrap_throttle(None);
                // A peer is never inserted just because a dial succeeded. The
                // routing table is fed by `peer_found`'s lookup check and by
                // query responders. rust's default `OnConnected` inserts on
                // `ProtocolConfirmed`, which is precisely the path the check
                // exists to gate — a peer that merely accepts a connection
                // would land in the table without ever answering a FIND_NODE.
                kad_cfg.set_kbucket_inserts(kad::BucketInserts::Manual);

                let store = MemoryStore::new(local_peer_id);
                let kad = kad::Behaviour::with_config(local_peer_id, store, kad_cfg);
                let mut identify_config =
                    identify::Config::new("/ipfs/id/1.0.0".to_string(), local_public_key)
                        .with_push_listen_addr_updates(identify_push);
                if let Some(agent_version) = agent_version {
                    identify_config = identify_config.with_agent_version(agent_version);
                }
                let identify = identify::Behaviour::new(identify_config);
                let relay_server = libp2p::relay::Behaviour::new(
                    local_peer_id,
                    if self.relay_server {
                        relay_server_config()
                    } else {
                        relay_server_disabled()
                    },
                );
                Behaviour::new(
                    local_peer_id,
                    relay_client,
                    relay_server,
                    kad,
                    identify,
                    hole_punching,
                    rcmgr,
                )
            })
            // `Behaviour` implements `NetworkBehaviour`, so `with_behaviour`
            // returns `Result<_, Infallible>`.
            .expect("infallible: Behaviour is a NetworkBehaviour")
            // There is no idle-connection timeout: a connection stays up until
            // the conn manager trims it, the peer closes it, or the transport
            // fails. rust's default would silently drop an otherwise healthy
            // connection after 5 minutes of no traffic, which shows up as
            // peers leaving the routing table for no reason. Set it high
            // enough that the conn manager is the only thing that trims.
            .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(60 * 30)))
            .build();
        // Two modes are distinguished: server mode pins Server, everything
        // else follows reachability.
        //
        // rust's auto mode is too eager: it turns Server as soon as *any*
        // confirmed external address exists, and a circuit-relay reservation
        // counts as one — so a NAT-ed node with a relay reservation would
        // start answering DHT queries it cannot serve. A node without an
        // operator-declared address therefore starts as Client and only the
        // reachability events in the actor switch it.
        if client_mode {
            // A pinned client never answers and never follows reachability,
            // even with a declared public address.
            swarm.behaviour_mut().kad.set_mode(Some(kad::Mode::Client));
        } else if server_mode || !self.external_addrs.is_empty() {
            swarm.behaviour_mut().kad.set_mode(Some(kad::Mode::Server));
        } else {
            swarm.behaviour_mut().kad.set_mode(Some(kad::Mode::Client));
        }

        // A single listen failure is logged and the node keeps running; one
        // unavailable address family must not prevent the others from
        // listening.
        for addr in &self.listen_addrs {
            if let Err(error) = swarm.listen_on(addr.clone()) {
                tracing::warn!(%addr, %error, "listen address failed");
            }
        }

        // Operator-declared reachability. `add_external_address` marks the
        // address confirmed, which is what the relay server gates its HOP
        // protocol on. Identify advertises these too, so they are what the
        // network learns.
        for addr in &self.external_addrs {
            swarm.add_external_address(addr.clone());
        }

        let (tx, rx) = mpsc::channel(64);
        // Streams answer `conn_info()` by asking the actor.
        swarm.behaviour_mut().stream.set_command_tx(tx.clone());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // The AutoNATv2 provider state is created before the host so the
        // actor's peer bookkeeping and the client path share it. The
        // confirmed-address slot exists from the start; the tracker task fills
        // it once the node is built.
        let autonat_v2 = if self.autonat_v2 {
            Some(crate::autonat_v2::AutoNat::new())
        } else {
            None
        };
        let confirmed = self.autonat_v2.then(crate::autonat_v2::new_confirmed_slot);

        // NAT discovery runs in its own task, so a router that never answers
        // SSDP cannot delay the swarm's first poll.
        let nat = if self.nat_port_map {
            let (channel, _handle) = crate::nat::task::spawn(shutdown_rx.clone());
            Some(channel)
        } else {
            None
        };

        let conn_limits = match (self.conn_low, self.conn_high) {
            (Some(low), Some(high)) => Some(ConnLimits {
                low,
                high,
                grace: self.conn_grace,
                silence: self.conn_silence,
            }),
            _ => None,
        };
        // The tracker handle slot, shared between the actor's `State` (which
        // feeds `UpdateAddrs`) and the `Node` handle. The tracker itself is
        // spawned after the handle exists, because it probes through
        // `Node::get_reachability`.
        let tracker_slot: std::sync::Arc<
            std::sync::Mutex<Option<std::sync::Arc<crate::autonat_v2::TrackerHandle>>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(None));
        let maintain = node::Maintenance {
            fix_low_peers: fix_low_peers_interval,
            refresh_cpl_limit: dht.refresh_cpl_limit,
            refresh: refresh_interval,
            // AutoRelay is independent of the DHT mode, so keep the two
            // decoupled.
            autorelay: self.autorelay.clone(),
            server_mode_auto: !server_mode && !client_mode,
            lookup_check_concurrency: dht.lookup_check_concurrency,
            routing_table_check_concurrency: dht.routing_table_check_concurrency,
            // Derived from the refresh interval and the alpha/K ratio; the
            // actor owns the formula so the DHT parameters stay in one place.
            liveness_threshold: liveness_threshold_for(&dht),
            // The same α the kademlia behaviour was configured with, not the
            // raw field: a zero in `DhtConfig` means "use the default", and
            // using the raw value here would leave the actor with α=0 while
            // the query engine ran with 10.
            alpha: concurrency.get(),
            // The AutoNAT service's enable/disable channel. `None` when the
            // NAT service was not enabled.
            nat_enabled: if self.nat_service {
                Some(nat_enabled_tx)
            } else {
                None
            },
            nat,
            autonat_v2: autonat_v2.clone(),
            confirmed: confirmed.clone(),
            external_addrs: self.external_addrs.clone(),
            addrs_factory: self.addrs_factory.take(),
            tracker: tracker_slot.clone(),
        };
        let actor = node::spawn(swarm, rx, shutdown_rx, conn_limits, maintain);

        let node = crate::node_handle::Node {
            tx,
            shutdown: shutdown_tx,
            local_peer_id,
            keypair: identity,
            bandwidth: traffic_counters,
            dial_timeout: self.dial_timeout,
            dial_back_queues: if self.autonat_v2 {
                Some(crate::autonat_v2::client::new_dial_back_queues())
            } else {
                None
            },
            autonat_v2: autonat_v2.clone(),
            // Filled in below, once the server exists: the handle needs it only
            // for `Close`.
            autonat_server: std::sync::Arc::new(std::sync::Mutex::new(None)),
            tracker: tracker_slot.clone(),
            actor: std::sync::Arc::new(std::sync::Mutex::new(Some(actor))),
        };

        if self.nat_service {
            // The AutoNAT split: the handler lives on the main host, the
            // dial-back on a throwaway swarm.
            let dialer = crate::nat_service::build_dialer()?;
            let (dial_tx, dial_rx) = mpsc::channel(64);
            let dial_shutdown = node.shutdown.subscribe();
            crate::nat_service::spawn_dialer(dialer, dial_rx, dial_shutdown);
            let service = std::sync::Arc::new(libp2p::autonat::Service::new(
                crate::nat_service::SwarmDialer::new(dial_tx),
                libp2p::autonat::v1::service::Config::default(),
            ));
            // The handler is installed at construction, so the protocol is
            // advertised from the first connection identify sees.
            let inbound = node
                .set_stream_handler(libp2p::autonat::DEFAULT_PROTOCOL_NAME.as_ref())
                .await?;
            // The reachability switch: the actor sends `true`/`false` on every
            // `StatusChanged`, and the task registers or unregisters the
            // handler.
            crate::nat_service::spawn_server(
                node.clone(),
                service,
                inbound,
                nat_enabled_rx,
                node.shutdown.subscribe(),
            );
        }

        if let Some(autonat) = autonat_v2 {
            // The dial-back runs from its own swarm, so
            // `ClosePeer`/`ClearAddrs` cannot touch the main host's
            // connections.
            let dialer = crate::autonat_v2::dialer::build()?;
            let (dial_tx, dial_rx) = mpsc::channel(64);
            crate::autonat_v2::dialer::spawn(dialer, dial_rx, node.shutdown.subscribe());
            let server = std::sync::Arc::new(crate::autonat_v2::server::Server::new(dial_tx));
            *node
                .autonat_server
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(server.clone());
            // The server handler is installed when the server starts, i.e.
            // from the first connection.
            let inbound = node
                .set_stream_handler(crate::autonat_v2::DIAL_PROTOCOL)
                .await?;
            server.spawn(inbound);
            // The client handler for `/libp2p/autonat/2/dial-back`.
            let dial_back = node
                .set_stream_handler(crate::autonat_v2::DIAL_BACK_PROTOCOL)
                .await?;
            crate::autonat_v2::spawn_dial_back_handler(node.clone(), dial_back);
            // The address reachability tracker publishes into the slot the
            // actor already holds.
            //
            // `confirmed` exists exactly when `autonat_v2` does (both are
            // derived from `self.autonat_v2`), and dropping the handle stops
            // the tracker, so it is only ever spawned when it can be stored.
            let slot =
                confirmed.expect("the confirmed-address slot exists whenever autonatv2 does");
            let tracker = crate::autonat_v2::tracker::spawn(
                node.clone(),
                autonat.clone(),
                Some(slot),
                self.autonat_v2_timing,
            );
            node.set_tracker(tracker).await;
        }

        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the two changed QUIC knobs: the 15 s keep-alive and the unchanged
    /// 30 s idle timeout.
    #[test]
    fn quic_defaults_match_expected() {
        let keypair = libp2p::identity::Keypair::generate_ed25519();
        let config = quic_config(libp2p::quic::Config::new(&keypair));

        assert_eq!(config.keep_alive_interval, Duration::from_secs(15));
        assert_eq!(config.max_idle_timeout, 30_000);

        // The remaining QUIC knobs already match these rust defaults.
        assert_eq!(config.handshake_timeout, Duration::from_secs(5));
        assert_eq!(config.max_concurrent_stream_limit, 256);
        assert_eq!(config.max_stream_data, 10_000_000);
        assert_eq!(config.max_connection_data, 15_000_000);
    }
}
