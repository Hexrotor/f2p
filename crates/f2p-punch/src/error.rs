//! Error type for address discovery and punching.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("timed out waiting for {0}")]
    Timeout(&'static str),

    #[error("invalid STUN response: {0}")]
    Stun(&'static str),

    #[error("invalid punching input: {0}")]
    Invalid(&'static str),

    #[error("QUIC error: {0}")]
    Quinn(String),

    #[error("direct connection error: {0}")]
    Direct(String),
}

pub type Result<T> = std::result::Result<T, Error>;
