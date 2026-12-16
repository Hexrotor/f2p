//! UPnP IGD backend.
//!
//! Discovery enumerates IGD1 (`WANConnectionDevice:1`) and IGD2 (`:2`)
//! services over SSDP and requires `GetNATRSIPStatus().NewNATEnabled` before
//! accepting a device. `igd-next` performs the same SSDP search and the same
//! SOAP calls, so the backend wraps its `Gateway` with the required semantics
//! rather than reimplementing SOAP.
//!
//! Three behaviours are reproduced explicitly:
//!
//! * a mapping request first reuses the external port this backend handed out
//!   before, and only then tries random ports, at most three times;
//! * when no local interface covers the gateway's subnet, the call reports
//!   `(0, nil)` — success with port 0;
//! * `delete_port_mapping` is silent for a port this backend never mapped.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use igd_next::{PortMappingProtocol, SearchOptions};
use tokio::sync::Mutex;

use super::MappingError;

/// A port in `[10000, 65535)`, drawn from one global random source.
fn random_port() -> u16 {
    use rand::RngExt;
    rand::rng().random_range(10_000..65_535u16)
}

/// Map a protocol name to its UPnP port-mapping protocol.
fn map_protocol(protocol: &str) -> Result<PortMappingProtocol, MappingError> {
    match protocol {
        "udp" => Ok(PortMappingProtocol::UDP),
        "tcp" => Ok(PortMappingProtocol::TCP),
        other => Err(MappingError::Other(format!("invalid protocol: {other}"))),
    }
}

/// Subnet containment for interface addresses. A zero netmask without a prefix
/// length carries no subnet information and must never match every address.
fn v4_contains(net: &if_addrs::Ifv4Addr, ip: Ipv4Addr) -> bool {
    let mask = if net.netmask != Ipv4Addr::UNSPECIFIED {
        net.netmask
    } else if net.prefixlen > 0 {
        Ipv4Addr::from(u32::MAX << (32 - u32::from(net.prefixlen.min(32))))
    } else {
        return false;
    };
    u32::from(net.ip) & u32::from(mask) == u32::from(ip) & u32::from(mask)
}

fn v6_contains(net: &if_addrs::Ifv6Addr, ip: Ipv6Addr) -> bool {
    let mask = if net.netmask != Ipv6Addr::UNSPECIFIED {
        net.netmask
    } else if net.prefixlen > 0 {
        let bits = u32::from(net.prefixlen.min(128));
        Ipv6Addr::from(u128::MAX << (128 - bits))
    } else {
        return false;
    };
    u128::from(net.ip) & u128::from(mask) == u128::from(ip) & u128::from(mask)
}

/// The UPnP device.
#[derive(Clone)]
pub struct Upnp {
    /// The `igd-next` gateway. It is `Clone` and holds no connection, so a
    /// second handle is a second SOAP client.
    gateway: Arc<igd_next::Gateway>,
    /// Protocol and internal port to the external port this backend last used.
    ports: Arc<Mutex<HashMap<(String, u16), u16>>>,
    /// The address read once at discovery, cached before the background
    /// refresh starts.
    ext_addr: Option<IpAddr>,
    /// The gateway's own address, read per call from the SSDP location;
    /// `igd-next` keeps it in `addr`.
    device_addr: IpAddr,
}

impl Upnp {
    /// One discovery search: `igd-next` speaks IGD1 and IGD2 in the same
    /// `search_gateway` call, so no two-pass ordering is needed here.
    pub async fn discover() -> Option<Self> {
        let options = SearchOptions::default();
        let gateway = tokio::task::spawn_blocking(move || igd_next::search_gateway(options))
            .await
            .ok()?
            .ok()?;
        let device_addr = gateway.addr.ip();
        let ext_gateway = gateway.clone();
        let ext_addr = tokio::task::spawn_blocking(move || ext_gateway.get_external_ip())
            .await
            .ok()
            .and_then(Result::ok);
        Some(Self {
            gateway: Arc::new(gateway),
            ports: Arc::new(Mutex::new(HashMap::new())),
            ext_addr,
            device_addr,
        })
    }

    /// The gateway's own address.
    pub fn device_address(&self) -> Option<IpAddr> {
        Some(self.device_addr)
    }

    pub fn cached_external_address(&self) -> Option<IpAddr> {
        self.ext_addr
    }

    /// Ask the gateway for its external IP.
    pub async fn get_external_address(&self) -> Option<IpAddr> {
        let gw = self.gateway.clone();
        tokio::task::spawn_blocking(move || gw.get_external_ip())
            .await
            .ok()?
            .ok()
    }

    /// Our address on the interface whose subnet contains the gateway.
    /// `None` becomes a successful port-0 mapping in `add_port_mapping`.
    fn internal_address(&self) -> Option<IpAddr> {
        let gateway = self.device_addr;
        let interfaces = if_addrs::get_if_addrs().ok()?;
        for iface in interfaces {
            match (gateway, iface.addr) {
                (IpAddr::V4(gw), if_addrs::IfAddr::V4(net))
                    if !net.ip.is_unspecified()
                        && !net.ip.is_loopback()
                        && v4_contains(&net, gw) =>
                {
                    return Some(IpAddr::V4(net.ip));
                }
                (IpAddr::V6(gw), if_addrs::IfAddr::V6(net))
                    if !net.ip.is_unspecified()
                        && !net.ip.is_loopback()
                        && v6_contains(&net, gw) =>
                {
                    return Some(IpAddr::V6(net.ip));
                }
                _ => {}
            }
        }
        None
    }

    /// Map an internal port: reuse the previous external port when possible,
    /// then try random ports.
    pub async fn add_port_mapping(
        &self,
        protocol: &str,
        internal_port: u16,
        description: &str,
        timeout: Duration,
    ) -> Result<u16, MappingError> {
        let Some(internal_ip) = self.internal_address() else {
            // No local interface covers the gateway: report success with
            // port 0.
            return Ok(0);
        };
        let map_proto = map_protocol(protocol)?;
        let timeout_seconds = timeout.as_secs() as u32;
        let local = SocketAddr::new(internal_ip, internal_port);
        let key = (protocol.to_string(), internal_port);

        // First retry the external port used before.
        let existing = { self.ports.lock().await.get(&key).copied() };
        if let Some(external_port) = existing.filter(|p| *p > 0) {
            let gw = self.gateway.clone();
            let desc = description.to_string();
            let res = tokio::task::spawn_blocking(move || {
                gw.add_port(map_proto, external_port, local, timeout_seconds, &desc)
            })
            .await;
            if matches!(res, Ok(Ok(()))) {
                return Ok(external_port);
            }
        }

        // Then up to three random ports.
        let mut last_err = String::new();
        for _ in 0..3 {
            let external_port = random_port();
            let gw = self.gateway.clone();
            let desc = description.to_string();
            match tokio::task::spawn_blocking(move || {
                gw.add_port(map_proto, external_port, local, timeout_seconds, &desc)
            })
            .await
            {
                Ok(Ok(())) => {
                    self.ports.lock().await.insert(key.clone(), external_port);
                    return Ok(external_port);
                }
                Ok(Err(e)) => last_err = e.to_string(),
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(MappingError::Other(last_err))
    }

    /// Delete a mapping; unknown ports are a silent success.
    pub async fn delete_port_mapping(
        &self,
        protocol: &str,
        internal_port: u16,
    ) -> Result<(), MappingError> {
        let map_proto = map_protocol(protocol)?;
        let external_port = {
            self.ports
                .lock()
                .await
                .remove(&(protocol.to_string(), internal_port))
        };
        let Some(external_port) = external_port.filter(|p| *p > 0) else {
            return Ok(());
        };
        let gw = self.gateway.clone();
        match tokio::task::spawn_blocking(move || gw.remove_port(map_proto, external_port)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(MappingError::Other(e.to_string())),
            Err(e) => Err(MappingError::Other(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_protocol_matches_expected() {
        assert!(matches!(map_protocol("tcp"), Ok(PortMappingProtocol::TCP)));
        assert!(matches!(map_protocol("udp"), Ok(PortMappingProtocol::UDP)));
        assert!(map_protocol("sctp").is_err());
    }

    #[test]
    fn random_port_is_in_expected_range() {
        // A random port is drawn from `[10000, 65535)`.
        for _ in 0..1000 {
            let p = random_port();
            assert!((10_000..65_535).contains(&p), "{p}");
        }
    }

    #[test]
    fn subnet_contains_matches_netmask() {
        let net = if_addrs::Ifv4Addr {
            ip: Ipv4Addr::new(192, 168, 1, 10),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            prefixlen: 24,
            broadcast: None,
        };
        assert!(v4_contains(&net, Ipv4Addr::new(192, 168, 1, 1)));
        assert!(!v4_contains(&net, Ipv4Addr::new(192, 168, 2, 1)));

        let no_mask = if_addrs::Ifv4Addr {
            ip: Ipv4Addr::new(192, 168, 1, 10),
            netmask: Ipv4Addr::UNSPECIFIED,
            prefixlen: 0,
            broadcast: None,
        };
        assert!(!v4_contains(&no_mask, Ipv4Addr::new(192, 168, 1, 1)));

        let prefix_only = if_addrs::Ifv4Addr {
            netmask: Ipv4Addr::UNSPECIFIED,
            prefixlen: 24,
            ..net
        };
        assert!(v4_contains(&prefix_only, Ipv4Addr::new(192, 168, 1, 1)));
        assert!(!v4_contains(&prefix_only, Ipv4Addr::new(192, 168, 2, 1)));
    }
}
