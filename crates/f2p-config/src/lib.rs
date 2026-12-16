//! Configuration for f2p.
//!
//! The file format is TOML. Existing files keep the same field names, and
//! optional tuning fields may be added, but an existing field never changes
//! meaning. Validation is strict: service names, `host:port` addresses and
//! password sources are checked before any identity or password is used.

mod error;
mod identity;
mod load;
mod password;
mod schema;

pub use error::{Error, Result};
pub use identity::{GeneratedIdentity, decode_keypair};
pub use load::{
    DEFAULT_LISTEN, MAX_HOST_PORT_CHARS, MAX_SERVICE_NAME_CHARS, default_config_path,
    host_port_error, service_name_char_allowed, service_name_error,
};
pub use password::{
    MAX_PASSWORD_CHARS, MIN_PASSWORD_CHARS, Password, hash_password, password_char_allowed,
    verify_password,
};
pub use schema::{
    ClientConfig, CommonConfig, Config, IdentityConfig, LocalServiceConfig, ServerConfig,
    ServiceConfig,
};
