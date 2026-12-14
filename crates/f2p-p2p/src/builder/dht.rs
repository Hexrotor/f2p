//! `DhtConfig`: the DHT parameters the node exposes.

use std::time::Duration;

/// DHT parameters: protocol namespace, Kademlia parameters, refresh cadence
/// and mode.
#[derive(Debug, Clone)]
pub struct DhtConfig {
    /// The protocol namespace prefix. Empty means the public `/ipfs` namespace
    /// (`/ipfs/kad/1.0.0`); anything else yields `/<prefix>/kad/1.0.0`, which
    /// is mutually invisible with the public DHT.
    pub protocol_prefix: String,
    /// Kademlia bucket size (K).
    pub bucket_size: usize,
    /// Lookup concurrency (α).
    pub concurrency: usize,
    /// Lookup resiliency (β): how many of the closest live peers must have
    /// answered before a lookup may stop.
    pub resiliency: usize,
    /// Routing-table refresh period.
    pub refresh_interval: Duration,
    /// How often the `fixLowPeers` routine runs. Default 2 minutes; this is a
    /// local maintenance cadence and does not change the wire protocol.
    pub fix_low_peers_interval: Duration,
    /// Extension: cap the per-refresh CPL walk at `0..=N`, where CPL 0 is the
    /// farthest bucket. `0` means no cap; `N > 0` walks only CPLs `0..=N` on
    /// every pass. `queryForSelf` still runs, so the node stays findable;
    /// buckets beyond N are not walked. Wire-neutral.
    pub refresh_cpl_limit: usize,
    /// Whether the DHT is pinned to server mode. When false the DHT starts as
    /// a client and follows AutoNAT reachability (auto mode).
    pub server_mode: bool,
    /// Whether the DHT is pinned to client mode: it never answers queries and
    /// never follows reachability. Mutually exclusive with
    /// [`Self::server_mode`]; the last call wins.
    pub client_mode: bool,
    /// How many `peer_found` probes may run at once.
    ///
    /// The default is 256; lowering it is a caller policy, not part of the DHT
    /// protocol.
    pub lookup_check_concurrency: usize,
    /// How many `pingAndEvictPeers` liveness checks may run at once.
    ///
    /// The default is 0, i.e. unbounded.
    pub routing_table_check_concurrency: usize,
}

impl DhtConfig {
    /// The public IPFS DHT: K = 20, α = 10, β = 3.
    ///
    /// The mode defaults to auto: the DHT starts as a client and switches to
    /// server when AutoNAT reports the node public. Use [`DhtConfig::server`]
    /// to pin it.
    pub fn public() -> Self {
        Self {
            protocol_prefix: String::new(),
            bucket_size: 20,
            concurrency: 10,
            resiliency: 3,
            refresh_interval: Duration::from_secs(10 * 60),
            fix_low_peers_interval: crate::dht::bootstrap::FIX_LOW_PEERS_INTERVAL,
            refresh_cpl_limit: 0,
            server_mode: false,
            client_mode: false,
            lookup_check_concurrency: 256,
            routing_table_check_concurrency: 0,
        }
    }

    /// A self-hosted network: a custom prefix uses K=10, α=4 (server: α=2) and
    /// β=2, and refreshes every 15 minutes.
    ///
    /// `lookup_check_concurrency` and `routing_table_check_concurrency` take the
    /// smaller values a constrained deployment needs: 8 and 16, or 1 and 16
    /// when the server mode is pinned.
    pub fn private(prefix: impl Into<String>) -> Self {
        Self {
            protocol_prefix: prefix.into(),
            bucket_size: 10,
            concurrency: 4,
            resiliency: 2,
            refresh_interval: Duration::from_secs(15 * 60),
            fix_low_peers_interval: crate::dht::bootstrap::FIX_LOW_PEERS_INTERVAL,
            refresh_cpl_limit: 0,
            server_mode: false,
            client_mode: false,
            lookup_check_concurrency: 8,
            routing_table_check_concurrency: 16,
        }
    }

    /// Pin the DHT to server mode.
    ///
    /// A pinned node never follows reachability again.
    ///
    /// On a custom prefix this also sets the lookup-check concurrency to 1, the
    /// profile a private-network server needs. The public DHT keeps 256 either
    /// way.
    pub fn server(mut self) -> Self {
        self.server_mode = true;
        self.client_mode = false;
        if !self.protocol_prefix.is_empty() && self.protocol_prefix != "/ipfs" {
            self.lookup_check_concurrency = 1;
        }
        self
    }

    /// Pin the DHT to client mode: the node uses the DHT for its own lookups
    /// but never answers queries and never follows reachability. A pinned
    /// client stays a client even when a public address exists.
    pub fn client(mut self) -> Self {
        self.client_mode = true;
        self.server_mode = false;
        self
    }

    /// The `fixLowPeers` interval actually used: a zero falls back to the
    /// 2-minute default, the same "option not passed" semantics as the numeric
    /// fields.
    pub(crate) fn effective_fix_low_peers_interval(&self) -> Duration {
        if self.fix_low_peers_interval.is_zero() {
            crate::dht::bootstrap::FIX_LOW_PEERS_INTERVAL
        } else {
            self.fix_low_peers_interval
        }
    }

    /// The Kademlia protocol string derived from the prefix: prefix `/p2plab`
    /// yields `/p2plab/kad/1.0.0`.
    pub(super) fn protocol_name(&self) -> String {
        if self.protocol_prefix.is_empty() {
            "/ipfs/kad/1.0.0".to_string()
        } else {
            format!("{}/kad/1.0.0", self.protocol_prefix.trim_end_matches('/'))
        }
    }
}

/// Default Kademlia bucket size (K).
pub(crate) const DEFAULT_BUCKET_SIZE: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(20).unwrap();
/// Default lookup concurrency (α).
pub(crate) const DEFAULT_CONCURRENCY: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(10).unwrap();
/// Default lookup resiliency (β).
pub(super) const DEFAULT_RESILIENCY: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(3).unwrap();

/// Zero means "option not passed": defaults are applied before user options,
/// so a zero value never reaches the routing table.
pub(super) fn nonzero_or(value: usize, default: std::num::NonZeroUsize) -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(value).unwrap_or(default)
}

impl Default for DhtConfig {
    fn default() -> Self {
        Self::public()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_pins_and_the_last_mode_call_wins() {
        let client = DhtConfig::public().client();
        assert!(client.client_mode);
        assert!(!client.server_mode);

        let server = DhtConfig::public().client().server();
        assert!(server.server_mode);
        assert!(!server.client_mode);

        let client_again = DhtConfig::public().server().client();
        assert!(client_again.client_mode);
        assert!(!client_again.server_mode);

        let private = DhtConfig::private("/p2plab").client();
        assert!(private.client_mode);
        assert!(!private.server_mode);
    }

    #[test]
    fn fix_low_peers_interval_defaults_and_override() {
        assert_eq!(
            DhtConfig::public().fix_low_peers_interval,
            Duration::from_secs(2 * 60)
        );
        let mut custom = DhtConfig::public();
        custom.fix_low_peers_interval = Duration::from_secs(30);
        assert_eq!(custom.fix_low_peers_interval, Duration::from_secs(30));

        // Zero means "not passed": the 2-minute default.
        let mut zero = DhtConfig::public();
        zero.fix_low_peers_interval = Duration::ZERO;
        assert_eq!(
            zero.effective_fix_low_peers_interval(),
            Duration::from_secs(2 * 60)
        );

        // The CPL walk cap is off by default, i.e. the full walk.
        assert_eq!(DhtConfig::public().refresh_cpl_limit, 0);
        let mut capped = DhtConfig::public();
        capped.refresh_cpl_limit = 7;
        assert_eq!(capped.refresh_cpl_limit, 7);
    }
}
