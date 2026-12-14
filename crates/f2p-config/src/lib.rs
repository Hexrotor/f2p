//! Configuration for f2p.
//!
//! The file format is TOML. Existing files keep the same field names and
//! value ranges, so an upgrade does not require rewriting them. Optional
//! tuning fields may be added, but an existing field never changes meaning.

mod error;
mod identity;
mod load;
mod password;
mod schema;

pub use error::{Error, Result};
pub use identity::{GeneratedIdentity, decode_keypair};
pub use load::{DEFAULT_LISTEN, default_config_path};
pub use password::{Password, hash_password, verify_password};
pub use schema::{
    ClientConfig, CommonConfig, Config, IdentityConfig, LocalServiceConfig, ServerConfig,
    ServiceConfig,
};
