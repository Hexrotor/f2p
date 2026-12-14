//! Error type shared by the wire-format helpers.

/// A malformed or oversized wire value.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("message is {size} bytes; the limit is {limit}")]
    MessageTooLarge { size: usize, limit: usize },

    #[error("truncated frame: declared {declared} bytes, have {available}")]
    Truncated { declared: usize, available: usize },

    #[error("trailing bytes after a complete frame")]
    TrailingBytes,

    #[error("invalid signaling message: {0}")]
    InvalidSignal(&'static str),

    #[error("invalid zstd frame: {0}")]
    InvalidZstd(&'static str),

    #[error(transparent)]
    Protobuf(#[from] prost::DecodeError),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
