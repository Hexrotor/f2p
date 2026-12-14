//! The NAT device both backends implement.
//!
//! There are two implementations, UPnP and NAT-PMP, and discovery picks
//! between them. The enum below is that set, and the two submodules are the
//! backends.

pub mod pmp;
pub mod upnp;

use std::net::IpAddr;
use std::time::Duration;

/// Mapping errors surface as an error string here: the only caller logs it
/// and falls back to the other backend, so the shape of the error carries no
/// behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingError {
    /// The device answered with an error, or the request never left.
    Other(String),
}

impl std::fmt::Display for MappingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MappingError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for MappingError {}

/// A discovered NAT device.
#[derive(Clone)]
pub enum Device {
    Upnp(upnp::Upnp),
    Pmp(pmp::Pmp),
}

impl Device {
    /// The gateway's own address.
    pub fn device_address(&self) -> Option<IpAddr> {
        match self {
            Device::Upnp(u) => u.device_address(),
            Device::Pmp(p) => p.device_address(),
        }
    }

    /// Ask the gateway for its external address.
    pub async fn get_external_address(&self) -> Option<IpAddr> {
        match self {
            Device::Upnp(u) => u.get_external_address().await,
            Device::Pmp(p) => p.get_external_address().await,
        }
    }

    /// The address cached at discovery time, before any background refresh.
    /// It is the same call, made once at construction.
    pub fn external_address_cached(&self) -> Option<IpAddr> {
        match self {
            Device::Upnp(u) => u.cached_external_address(),
            Device::Pmp(p) => p.cached_external_address(),
        }
    }

    /// Add a port mapping and return the external port.
    pub async fn add_port_mapping(
        &self,
        protocol: &str,
        internal_port: u16,
        description: &str,
        timeout: Duration,
    ) -> Result<u16, MappingError> {
        match self {
            Device::Upnp(u) => {
                u.add_port_mapping(protocol, internal_port, description, timeout)
                    .await
            }
            Device::Pmp(p) => p.add_port_mapping(protocol, internal_port, timeout).await,
        }
    }

    /// Delete a port mapping.
    pub async fn delete_port_mapping(
        &self,
        protocol: &str,
        internal_port: u16,
    ) -> Result<(), MappingError> {
        match self {
            Device::Upnp(u) => u.delete_port_mapping(protocol, internal_port).await,
            Device::Pmp(p) => p.delete_port_mapping(protocol, internal_port).await,
        }
    }
}
