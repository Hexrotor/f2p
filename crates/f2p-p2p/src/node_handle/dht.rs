use super::*;

impl Node {
    /// Find a peer through the DHT and return its known addresses.
    pub async fn find_peer(&self, target: PeerId, timeout: Duration) -> Result<PeerInfo> {
        crate::dht::find::find_peer(self, target, timeout).await
    }

    /// Start DHT bootstrap in the background.
    ///
    /// Fire and forget: it signals the low-peer pass and requests a refresh.
    /// The refresh is a self lookup — one lookup of our own ID — and it runs in
    /// the background. The call returns as soon as the request is queued, not
    /// when the refresh completes; use [`Node::refresh_self`] if you need to
    /// wait for the announcement to finish.
    pub async fn bootstrap(&self) -> Result<()> {
        self.send(|reply| Command::Bootstrap { reply }).await?
    }

    /// Refresh the routing table, waiting for the pass to finish.
    ///
    /// Unlike [`Node::bootstrap`]'s refresh — the non-blocking variant, dropped
    /// when one is already running — this request is never dropped: if a pass
    /// is in flight, a second one runs right after it.
    pub async fn refresh_routing_table(&self) -> Result<()> {
        self.send(|reply| Command::RefreshRoutingTable { reply })
            .await?
    }

    /// Refresh the routing table, waiting for the pass to finish, with every
    /// CPL refreshed regardless of when it was last refreshed.
    pub async fn force_refresh(&self) -> Result<()> {
        self.send(|reply| Command::ForceRefresh { reply }).await?
    }

    /// Look up our own peer ID.
    ///
    /// The k nodes closest to it learn our addresses from the connection this
    /// establishes, which is exactly how a freshly started node becomes
    /// findable by `find_peer` from anywhere in the DHT.
    pub async fn refresh_self(&self) -> Result<()> {
        self.send(|reply| Command::RefreshSelf { reply }).await?
    }

    /// The peers currently in the routing table.
    pub async fn routing_table_peers(&self) -> Result<Vec<PeerId>> {
        self.send(|reply| Command::RoutingTablePeers { reply })
            .await
    }

    /// How many k-buckets the routing table holds.
    ///
    /// The table starts with one bucket and unfolds the last one on demand, so
    /// this grows with the table. `bucket_count × bucket_size` is the capacity.
    pub async fn routing_table_bucket_count(&self) -> Result<usize> {
        self.send(|reply| Command::RoutingTableBucketCount { reply })
            .await
    }

    /// Low-level closest-peers query, as opposed to `find_peer`.
    ///
    /// The caller supplies the deadline rather than the DHT choosing one.
    pub async fn get_closest_peers(
        &self,
        key: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<PeerInfo>> {
        let out = self
            .send(|reply| Command::GetClosestPeers {
                key,
                timeout,
                stop_peer: None,
                // A completed closest-peers lookup resets the CPL bucket.
                reset_cpl: true,
                reply,
            })
            .await??;
        // A deadline hit reports the timeout but still carries the partial
        // peers. There is no way to hand back both through one `Result`, and
        // the error is the part a caller acts on, so it wins here; `find_peer`
        // is the operation that consumes the partial set.
        if out.deadline_hit {
            return Err(crate::Error::Timeout);
        }
        Ok(out.peers)
    }

    /// The lookup behind `find_peer`, with the target's stop condition: the
    /// lookup terminates as soon as `stop_peer` is connected. Also reports the
    /// lookup's final queried and waiting sets, which the acceptance rule
    /// reads.
    pub(crate) async fn get_closest_peers_until(
        &self,
        key: Vec<u8>,
        stop_peer: PeerId,
        timeout: Duration,
    ) -> Result<LookupOutcome> {
        self.send(|reply| Command::GetClosestPeers {
            key,
            timeout,
            stop_peer: Some(stop_peer),
            // `find_peer` does not reset the CPL bucket, unlike a plain
            // closest-peers lookup or a value search.
            reset_cpl: false,
            reply,
        })
        .await?
    }
}
