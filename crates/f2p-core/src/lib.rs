//! f2p control and forwarding core.

pub mod auth;
pub mod client;
pub mod control;
pub mod data;
mod datagram;
pub mod error;
pub mod heartbeat;
pub mod holepunch;
pub mod proxy;
mod scan_limit;
pub mod server;
pub mod services;
pub mod udp;
pub mod udp_forward;
pub mod zstd;

pub use client::{Client, ClientOptions, ClientReadyCallback, PasswordPrompt, Session};
pub use error::{Error, Result};
pub use server::{Server, ServerOptions};

/// Validated startup settings. The CLI can save a newly generated identity
/// before opening any sockets, without reading external passwords twice.
pub struct PreparedConfig(f2p_config::Config);

impl PreparedConfig {
    pub fn new(mut config: f2p_config::Config) -> Result<Self> {
        config.prepare()?;
        Ok(Self(config))
    }

    pub fn config(&self) -> &f2p_config::Config {
        &self.0
    }
}
