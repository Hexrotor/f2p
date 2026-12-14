//! Error type for configuration loading, identity handling and passwords.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("invalid TOML: {0}")]
    TomlDecode(String),

    #[error("could not encode TOML: {0}")]
    TomlEncode(#[from] toml::ser::Error),

    #[error("invalid base64 in identity.private_key: {0}")]
    Base64(#[from] base64::DecodeError),

    #[error("invalid identity private key: {0}")]
    PrivateKey(String),

    #[error("invalid peer id: {0}")]
    PeerId(String),

    #[error("identity.private_key is missing")]
    MissingPrivateKey,

    #[error("identity.peer_id is {configured}, but the private key belongs to {derived}")]
    PeerIdMismatch { configured: String, derived: String },

    #[error("invalid configuration: {0}")]
    Invalid(String),

    #[error("password hashing failed: {0}")]
    Password(String),
}

pub type Result<T> = std::result::Result<T, Error>;
