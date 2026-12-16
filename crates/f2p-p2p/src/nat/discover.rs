//! NAT discovery and selection.
//!
//! UPnP and NAT-PMP discovery run concurrently, every device either finds is
//! collected, and one is picked:
//!
//! * with none, `None`;
//! * with one, that one;
//! * with several, prefer the device whose address equals the default gateway
//!   and, among equals, the one discovered **last**.
//!
//! The "last" preference exists because UPnP discovery is deliberately
//! ordered IGD1 before IGD2 so IGD2 devices come out of the list later, and
//! later entries are the more upstream NAT. This module keeps that ordering:
//! [NAT-PMP, UPnP] with UPnP appended last, matching the two-goroutine
//! collection where NAT-PMP normally arrives first.

use std::net::IpAddr;

use super::device::pmp::Pmp;
use super::device::{Device, upnp::Upnp};

/// Discover every NAT device and select one.
pub async fn discover_gateway() -> Option<Device> {
    // Both discoveries run concurrently under one `DISCOVERY_TIMEOUT`: one
    // deadline wraps the whole call, and both observe it.
    let deadline = tokio::time::Instant::now() + super::table::DISCOVERY_TIMEOUT;
    let upnp = tokio::time::timeout_at(deadline, Upnp::discover());
    let pmp = tokio::time::timeout_at(deadline, Pmp::discover());
    let (upnp_res, pmp_res) = tokio::join!(upnp, pmp);
    let upnp = upnp_res.ok().flatten();
    let pmp = pmp_res.ok().flatten();

    // Results are appended **as they arrive**, and selection keeps the
    // **last** entry when the gateway heuristic does not decide otherwise.
    // NAT-PMP normally answers within a second while UPnP walks IG1 → IG2 →
    // GenIGDev, so on a dual-protocol router UPnP almost always ends up as
    // the last entry. `join!` has already waited for both, so the arrival
    // order is not observable here; ordering UPnP last reproduces the common
    // case and matches the selection's "prefer the most upstream device"
    // rationale.
    let mut nats: Vec<Device> = Vec::new();
    if let Some(p) = pmp {
        nats.push(Device::Pmp(p));
    }
    if let Some(u) = upnp {
        nats.push(Device::Upnp(u));
    }
    // The default gateway only breaks ties between multiple devices. Reading
    // it touches the full interface table (and, on Windows, ARP probes for
    // every gateway), so skip it when there is nothing to choose between and
    // keep the blocking call off the async runtime.
    let gateway = if nats.len() > 1 {
        match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(default_gateway)).await
        {
            Ok(Ok(gateway)) => gateway,
            _ => None,
        }
    } else {
        None
    };
    select(nats, gateway).await
}

/// The default gateway, used only by the multi-device selection.
fn default_gateway() -> Option<IpAddr> {
    let gw = default_net::get_default_gateway().ok()?.ip_addr;
    (!gw.is_unspecified() && !gw.is_loopback()).then_some(gw)
}

/// The selection half of discovery, split out so it can be tested without
/// any network.
pub async fn select(nats: Vec<Device>, gateway: Option<IpAddr>) -> Option<Device> {
    if nats.is_empty() {
        return None;
    }
    if nats.len() == 1 {
        return nats.into_iter().next();
    }
    let mut best_is_gw = false;
    let mut best_idx = 0usize;
    if let Some(gw) = gateway {
        best_is_gw = nats[0].device_address() == Some(gw);
    }
    for (i, nat) in nats.iter().enumerate().skip(1) {
        let is_gw = match gateway {
            Some(gw) => nat.device_address() == Some(gw),
            None => false,
        };
        // "Prefer gateways that actually match our known gateway address":
        // a matching candidate is never displaced by a non-matching one.
        if best_is_gw && !is_gw {
            continue;
        }
        best_is_gw = is_gw;
        best_idx = i;
    }
    // Return the winner.
    Some(nats.into_iter().nth(best_idx).expect("index in range"))
}

/// Start the rediscovery path: a fresh discovery, already bounded by the
/// shared [`DISCOVERY_TIMEOUT`](super::table::DISCOVERY_TIMEOUT) inside
/// [`discover_gateway`].
pub fn rediscover_future() -> futures::future::BoxFuture<'static, Option<Device>> {
    Box::pin(discover_gateway())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn select_with_no_candidates_is_none() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(rt.block_on(select(Vec::new(), None)).is_none());
    }

    // A real `Device` needs a live gateway, so the multi-candidate selection
    // rule is covered by construction rather than a unit test: `select`
    // implements the `best_is_gw && !is_gw` skip and the unconditional
    // "later wins" assignment.

    #[test]
    fn default_gateway_is_not_unspecified() {
        if let Some(gw) = default_gateway() {
            assert!(!gw.is_unspecified());
            assert!(!gw.is_loopback());
            let _ = Ipv4Addr::UNSPECIFIED;
        }
    }
}
