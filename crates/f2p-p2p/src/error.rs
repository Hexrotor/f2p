//! Public error type for node and DHT operations.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    /// No peer matched the lookup.
    #[error("peer not found")]
    NotFound,

    /// The caller's deadline expired with no usable answer.
    #[error("operation timed out")]
    Timeout,

    /// The routing table holds no peer to seed the lookup with: the query
    /// fails before it starts, and both `FindPeer` and `GetClosestPeers`
    /// propagate this error.
    #[error("failed to find any peer in table")]
    LookupFailure,

    #[error("invalid multiaddr: {0}")]
    InvalidMultiaddr(String),

    #[error(transparent)]
    InvalidRelaySeed(#[from] RelaySeedError),

    #[error("transport error: {0}")]
    Transport(String),

    /// No usable connection to the peer: either there is none, or the only
    /// one is relayed and the caller required a direct path (i.e. the caller
    /// did not allow a limited connection).
    #[error("no connection")]
    NoConnection,

    /// Every address of the peer is on dial backoff, so the dial failed
    /// without touching the network.
    #[error("dial backoff")]
    DialBackoff,

    /// A protocol id that is not a valid libp2p protocol string.
    #[error("invalid protocol: {0}")]
    InvalidProtocol(String),

    /// The peer does not speak any of the requested stream protocols.
    #[error("the peer does not support the requested protocol")]
    UnsupportedProtocols,

    /// The AutoNATv2 server set is empty, every server in it is throttled,
    /// or AutoNAT has been closed.
    #[error("no peers for autonat v2")]
    NoPeers,

    /// Every requested address was private and AutoNAT was not configured to
    /// allow them.
    #[error("private addresses cannot be verified with autonatv2")]
    PrivateAddrs,

    /// A resource reservation was refused by a scope or one of its edges.
    ///
    /// The rejection message is a scope check that reports the
    /// current/attempted/limit numbers.
    #[error("resource limit exceeded: {0}")]
    ResourceLimitExceeded(String),

    #[error("node shut down")]
    Closed,

    /// Signing with the host's identity key failed (libp2p-identity's
    /// `SigningError`, `keypair.rs`).
    #[error("signing failed: {0}")]
    Signing(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Why an explicit AutoRelay seed could not be registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RelaySeedError {
    #[error("AutoRelay is not enabled")]
    NotEnabled,

    #[error("the local peer cannot be a relay seed")]
    LocalPeer,

    #[error("no usable direct addresses were supplied")]
    NoUsableAddresses,

    #[error("the relay seed table is full")]
    TableFull,
}
