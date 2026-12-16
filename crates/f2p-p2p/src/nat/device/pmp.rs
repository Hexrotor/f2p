//! NAT-PMP backend.
//!
//! The gateway is discovered through the routing table and the client is
//! validated with one external-address call. Mappings are remembered per
//! protocol and internal port the same way as the UPnP backend. One asymmetry
//! is reproduced: `delete_port_mapping` only forgets the entry locally and
//! never sends a packet, because a NAT-PMP mapping expires on its own and the
//! mapping duration is one minute.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use super::super::pmp::Client;
use super::MappingError;

/// Return a random external port, shared with the UPnP backend.
fn random_port() -> u16 {
    use rand::RngExt;
    rand::rng().random_range(10_000..65_535u16)
}

/// NAT-PMP lifetime in seconds; zero means "delete" in RFC 6886, so a mapping
/// request must never send it.
fn lifetime_seconds(timeout: Duration) -> i32 {
    timeout.as_secs().clamp(1, i32::MAX as u64) as i32
}

/// The NAT-PMP device.
#[derive(Clone)]
pub struct Pmp {
    client: Client,
    gateway: IpAddr,
    /// Protocol and internal port to external port.
    ports: Arc<Mutex<HashMap<(String, u16), u16>>>,
    /// Discovery reads the external address once to validate the client; that
    /// answer becomes the initial cached value.
    ext_addr: Option<IpAddr>,
}

impl Pmp {
    /// Discover a NAT-PMP gateway: the gateway comes from the routing table,
    /// and the client is validated by one external-address call.
    pub async fn discover() -> Option<Self> {
        let gateway = tokio::task::spawn_blocking(gateway_v4)
            .await
            .ok()
            .flatten()?;
        // The discovery deadline is passed through; the caller's budget is
        // `DISCOVERY_TIMEOUT`.
        let client = Client::new(
            IpAddr::V4(gateway),
            Some(super::super::table::DISCOVERY_TIMEOUT),
        );
        let ext_addr = match client.get_external_address().await {
            Ok(r) => Some(IpAddr::V4(r.address)),
            // Any failure means "not a NAT-PMP router".
            Err(_) => return None,
        };
        Some(Self {
            client,
            gateway: IpAddr::V4(gateway),
            ports: Arc::new(Mutex::new(HashMap::new())),
            ext_addr,
        })
    }

    /// The gateway itself.
    pub fn device_address(&self) -> Option<IpAddr> {
        Some(self.gateway)
    }

    pub fn cached_external_address(&self) -> Option<IpAddr> {
        self.ext_addr
    }

    /// Ask the gateway for its external address.
    pub async fn get_external_address(&self) -> Option<IpAddr> {
        match self.client.get_external_address().await {
            Ok(r) => Some(IpAddr::V4(r.address)),
            Err(_) => None,
        }
    }

    /// Map an internal port: reuse the previous external port when possible,
    /// then try random ports.
    pub async fn add_port_mapping(
        &self,
        protocol: &str,
        internal_port: u16,
        timeout: Duration,
    ) -> Result<u16, MappingError> {
        // Lifetime 0 means delete in RFC 6886; never send it as a mapping
        // request.
        let lifetime = lifetime_seconds(timeout);
        let key = (protocol.to_string(), internal_port);
        // First retry the external port used before.
        let existing = { self.ports.lock().await.get(&key).copied() };
        if let Some(external_port) = existing.filter(|p| *p > 0) {
            let res = self
                .client
                .add_port_mapping(
                    protocol,
                    i32::from(internal_port),
                    i32::from(external_port),
                    lifetime,
                )
                .await;
            if let Ok(result) = res
                && result.mapped_external_port != 0
            {
                let mapped = result.mapped_external_port;
                self.ports.lock().await.insert(key.clone(), mapped);
                return Ok(mapped);
            }
        }

        // Then up to three random ports.
        let mut last_err = String::new();
        for _ in 0..3 {
            let external_port = random_port();
            match self
                .client
                .add_port_mapping(
                    protocol,
                    i32::from(internal_port),
                    i32::from(external_port),
                    lifetime,
                )
                .await
            {
                Ok(result) if result.mapped_external_port != 0 => {
                    let mapped = result.mapped_external_port;
                    self.ports.lock().await.insert(key.clone(), mapped);
                    return Ok(mapped);
                }
                Ok(_) => last_err = "gateway returned mapped port 0".to_string(),
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(MappingError::Other(last_err))
    }

    /// Delete the mapping locally only.
    pub async fn delete_port_mapping(
        &self,
        protocol: &str,
        internal_port: u16,
    ) -> Result<(), MappingError> {
        self.ports
            .lock()
            .await
            .remove(&(protocol.to_string(), internal_port));
        Ok(())
    }
}

/// The default gateway as an IPv4 address. This backend is IPv4-only: the
/// NAT-PMP reply carries four bytes and the route-table lookup asks for
/// `0.0.0.0`.
///
/// `default-net` walks the same route table (Windows `GetBestRoute2`, Linux
/// netlink), so this is a call into it rather than reimplemented plumbing.
/// It also reads the full interface table (including gateway ARP probes on
/// Windows), so async callers must run it on a blocking task instead of a
/// runtime worker.
pub fn gateway_v4() -> Option<Ipv4Addr> {
    let gateway = default_net::get_default_gateway().ok()?;
    match gateway.ip_addr {
        IpAddr::V4(v4) if !v4.is_unspecified() && !v4.is_loopback() => Some(v4),
        _ => None,
    }
}

/// Our address on the interface whose subnet contains the gateway.
///
/// It exists to satisfy the device interface but is never called — only the
/// UPnP backend reads its internal address, because NAT-PMP keys a mapping on
/// the protocol and internal port alone. It is kept because the interface has
/// the method.
#[allow(dead_code)]
pub fn internal_address(gateway: IpAddr) -> Option<IpAddr> {
    let IpAddr::V4(gw) = gateway else {
        return None;
    };
    for iface in if_addrs::get_if_addrs().ok()? {
        if let if_addrs::IfAddr::V4(net) = iface.addr {
            if net.ip.is_unspecified() || net.ip.is_loopback() {
                continue;
            }
            let mask = if net.netmask != Ipv4Addr::UNSPECIFIED {
                u32::from(net.netmask)
            } else if net.prefixlen > 0 {
                u32::MAX << (32 - u32::from(net.prefixlen.min(32)))
            } else {
                continue;
            };
            if u32::from(net.ip) & mask == u32::from(gw) & mask {
                return Some(IpAddr::V4(net.ip));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_port_is_in_expected_range() {
        for _ in 0..1000 {
            let p = random_port();
            assert!((10_000..65_535).contains(&p), "{p}");
        }
    }

    #[test]
    fn gateway_v4_is_a_v4_address_or_none() {
        // The only invariant the backend relies on: whatever comes back is
        // IPv4 and not 0.0.0.0, the "no gateway entry" case.
        if let Some(gw) = gateway_v4() {
            assert!(!gw.is_unspecified());
        }
    }

    #[test]
    fn find_internal_address_for_gateway() {
        // A gateway outside every interface subnet reports none.
        let unreachable = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 254));
        let got = internal_address(unreachable);
        assert!(got.is_none(), "unexpected {got:?}");
    }

    #[test]
    fn pmp_client_is_the_shared_protocol_implementation() {
        // The backend must use the shared client, not a second copy.
        let _c: Client = Client::new(IpAddr::V4(Ipv4Addr::LOCALHOST), None);
    }

    #[test]
    fn mapping_lifetime_is_never_zero() {
        assert_eq!(lifetime_seconds(Duration::ZERO), 1);
        assert_eq!(lifetime_seconds(Duration::from_millis(500)), 1);
        assert_eq!(lifetime_seconds(Duration::from_secs(60)), 60);
        assert_eq!(lifetime_seconds(Duration::from_secs(u64::MAX)), i32::MAX);
    }

    #[tokio::test]
    async fn mapped_ports_are_tracked_per_protocol() {
        let pmp = Pmp {
            client: Client::new(IpAddr::V4(Ipv4Addr::LOCALHOST), None),
            gateway: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ports: Arc::new(Mutex::new(HashMap::from([
                (("tcp".to_string(), 4000), 41000),
                (("udp".to_string(), 4000), 41001),
            ]))),
            ext_addr: None,
        };
        pmp.delete_port_mapping("tcp", 4000).await.unwrap();
        let ports = pmp.ports.lock().await;
        assert_eq!(ports.get(&("udp".to_string(), 4000)), Some(&41001));
        assert!(!ports.contains_key(&("tcp".to_string(), 4000)));
    }
}
