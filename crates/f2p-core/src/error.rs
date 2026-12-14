//! Error type shared by the control and data paths.

use f2p_proto::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] f2p_config::Error),

    #[error(transparent)]
    Net(#[from] f2p_net::Error),

    #[error(transparent)]
    Host(#[from] f2p_net::P2pError),

    #[error(transparent)]
    Wire(#[from] f2p_proto::Error),

    #[error(transparent)]
    Punch(#[from] f2p_punch::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("the server requires a password")]
    PasswordRequired,

    #[error("authentication failed: {0}")]
    Authentication(String),

    #[error("server rejected the service request: {code:?} {message}")]
    Service { code: ErrorCode, message: String },

    #[error("the control stream closed while waiting for {0}")]
    ControlClosed(&'static str),

    #[error("timed out waiting for {0}")]
    Timeout(&'static str),

    #[error("heartbeat timed out")]
    HeartbeatTimeout,

    #[error("server is shutting down: {0}")]
    ServerShutdown(String),

    #[error("the connection is relay-only; a direct path is required")]
    RelayOnly,

    #[error("invalid protocol message: {0}")]
    Protocol(String),

    #[error("invalid server address: {0}")]
    InvalidAddress(String),

    #[error("could not bind any enabled local listener: {0}")]
    NoLocalListeners(#[source] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Escapes control characters from text supplied by a peer before it reaches
/// logs or a terminal.
pub(crate) fn sanitized(text: &str) -> String {
    text.chars()
        .flat_map(char::escape_default)
        .take(256)
        .collect()
}
