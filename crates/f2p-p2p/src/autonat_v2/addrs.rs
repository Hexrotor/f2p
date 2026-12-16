//! Address-manager functionality behind the node's `Node::addrs()`.
//!
//! The node has no observed-address manager and no address factory, so
//! [`local_addrs`] combines only the listeners resolved through the
//! interfaces and the NAT mappings, then drops `/p2p-circuit` and unspecified
//! addresses.

use libp2p::Multiaddr;

use crate::autonat_v2::probe::has_ip_or_dns_component;
use libp2p::multiaddr::Protocol;

/// The address manager recomputes the host address set at this interval
/// regardless of whether a listener moved.
pub(crate) const ADDR_CHANGE_TICKR_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5);

/// Compute the local addresses from the inputs this crate has: interface
/// resolution and NAT mappings.
///
/// `listen_addrs` are the swarm's listeners; `nat_addrs` is the mapping table's
/// output for them; `iface_addrs` is the enumerated interface set, i.e. every
/// interface multiaddr minus link-local IPv6.
pub(crate) fn local_addrs(
    listen_addrs: &[Multiaddr],
    nat_addrs: &[Multiaddr],
    iface_addrs: &[Multiaddr],
) -> Vec<Multiaddr> {
    if listen_addrs.is_empty() {
        return Vec::new();
    }
    let mut final_addrs = Vec::with_capacity(8);
    // Resolve unspecified listen addresses over every interface address
    // first.
    final_addrs.extend(resolve_unspecified_addresses(listen_addrs, iface_addrs));
    // The NAT mapping of every listen address.
    final_addrs.extend(nat_addrs.iter().cloned());
    // Remove "/p2p-circuit" addresses: a circuit reservation is useless for
    // dialing, so it must not be probed or advertised.
    //
    // The filter matches any address carrying the component, not only the
    // bare `/p2p-circuit`, because the relay transport reports the full
    // `/ip4/<relay>/…/p2p-circuit/p2p/<self>`. Filtering only the bare form
    // would let a reservation through as a local address.
    final_addrs.retain(|a| !a.iter().any(|p| matches!(p, Protocol::P2pCircuit)));
    // Remove any unspecified address.
    final_addrs.retain(|a| !is_ip_unspecified(a));
    final_addrs.sort();
    final_addrs.dedup();
    final_addrs
}

/// The tracker's sets, each reduced to the addresses still in `local_addrs`.
/// The sort is load-bearing: `remove_not_in_source` needs sorted input.
pub(crate) fn confirmed_addrs(
    tracker: (Vec<Multiaddr>, Vec<Multiaddr>, Vec<Multiaddr>),
    local_addrs: &[Multiaddr],
) -> (Vec<Multiaddr>, Vec<Multiaddr>, Vec<Multiaddr>) {
    let mut local = local_addrs.to_vec();
    local.sort();
    let sort = |mut v: Vec<Multiaddr>| {
        v.sort();
        v
    };
    (
        remove_not_in_source(sort(tracker.0), &local),
        remove_not_in_source(sort(tracker.1), &local),
        remove_not_in_source(sort(tracker.2), &local),
    )
}

/// The dialable set for the reachability-tracker configuration: start from
/// the local addresses minus the unreachable ones. When the tracker exists
/// and no address is confirmed reachable, append the relay addresses.
///
/// Without a tracker, the v1 fallback applies: if the node's reachability is
/// private, drop public addresses and append the relay addresses.
pub(crate) fn get_dialable_addrs(
    local_addrs: &[Multiaddr],
    reachable_addrs: &[Multiaddr],
    unreachable_addrs: &[Multiaddr],
    relay_addrs: &[Multiaddr],
    has_reachability_tracker: bool,
    reachability_private_v1: bool,
) -> Vec<Multiaddr> {
    let mut sorted_local = local_addrs.to_vec();
    sorted_local.sort();
    let mut unreachable = unreachable_addrs.to_vec();
    unreachable.sort();
    let mut addrs = remove_in_source(sorted_local, &unreachable);
    if has_reachability_tracker {
        if reachable_addrs.is_empty() {
            addrs.extend(relay_addrs.iter().cloned());
        }
    } else if !relay_addrs.is_empty() && reachability_private_v1 {
        // The v1 fallback: drop public addresses and add the relay
        // addresses.
        addrs.retain(|a| !libp2p::autonat::v1::service::is_public_addr(a));
        addrs.extend(relay_addrs.iter().cloned());
    }
    addrs
}

/// Keep only the addresses that appear in `source`; both inputs must be
/// sorted.
pub(crate) fn remove_not_in_source(addrs: Vec<Multiaddr>, source: &[Multiaddr]) -> Vec<Multiaddr> {
    let mut j = 0usize;
    let mut out = Vec::with_capacity(addrs.len());
    for a in addrs {
        while j < source.len() && a > source[j] {
            j += 1;
        }
        if j == source.len() || a < source[j] {
            continue;
        }
        out.push(a);
    }
    out
}

/// Drop the addresses that appear in `source`; both inputs must be sorted.
pub(crate) fn remove_in_source(addrs: Vec<Multiaddr>, source: &[Multiaddr]) -> Vec<Multiaddr> {
    let mut j = 0usize;
    let mut out = Vec::with_capacity(addrs.len());
    for a in addrs {
        while j < source.len() && a > source[j] {
            j += 1;
        }
        if j < source.len() && a == source[j] {
            continue;
        }
        out.push(a);
    }
    out
}

/// The first component, after an optional `/ip6zone`, is `0.0.0.0` or `::`.
/// A leading zone is stripped only when an `/ip6` follows it; otherwise there
/// is no IP component and the predicate is false.
pub(crate) fn is_ip_unspecified(addr: &Multiaddr) -> bool {
    match zoneless_first(addr) {
        Some(libp2p::multiaddr::Protocol::Ip4(v4)) => v4.is_unspecified(),
        Some(libp2p::multiaddr::Protocol::Ip6(v6)) => v6.is_unspecified(),
        _ => false,
    }
}

/// The effective first component after stripping a leading `/ip6zone` pair:
/// `[zone, ip6, ...]` yields the `/ip6` component, anything else yields its
/// own first component, and `[zone, non-ip6, ...]` yields nothing.
pub(crate) fn zoneless_first(addr: &Multiaddr) -> Option<libp2p::multiaddr::Protocol<'_>> {
    use libp2p::multiaddr::Protocol;
    let mut iter = addr.iter();
    let first = iter.next()?;
    if matches!(first, Protocol::Ip6zone(_)) {
        match iter.next()? {
            p @ Protocol::Ip6(_) => Some(p),
            _ => None,
        }
    } else {
        Some(first)
    }
}

/// Resolve every unspecified address against the interface addresses.
fn resolve_unspecified_addresses(
    unspec_addrs: &[Multiaddr],
    iface_addrs: &[Multiaddr],
) -> Vec<Multiaddr> {
    let iface: Vec<Multiaddr> = if iface_addrs.is_empty() {
        cached_interface_multiaddrs()
    } else {
        iface_addrs.to_vec()
    };
    let mut out = Vec::new();
    for a in unspec_addrs {
        if let Some(resolved) = resolve_unspecified_address(a, &iface) {
            out.extend(resolved);
        }
    }
    out
}

/// A specified address is returned as-is; an unspecified one is rebuilt on
/// every interface address of the same first protocol.
fn resolve_unspecified_address(
    resolve: &Multiaddr,
    iface_addrs: &[Multiaddr],
) -> Option<Vec<Multiaddr>> {
    use libp2p::multiaddr::Protocol;
    let protos: Vec<Protocol<'_>> = resolve.iter().collect();
    let first = protos.first()?;
    // Only the split-off first component is tested for being unspecified. A
    // lone `/ip6zone` yields no IP component, so a zoned address counts as
    // specified here.
    let first_is_unspecified = match first {
        Protocol::Ip4(v4) => v4.is_unspecified(),
        Protocol::Ip6(v6) => v6.is_unspecified(),
        _ => false,
    };
    if !first_is_unspecified {
        return Some(vec![resolve.clone()]);
    }
    // Match interface addresses on the first component's protocol.
    let first_code = match first {
        Protocol::Ip4(_) => 4u8,
        Protocol::Ip6(_) => 6,
        _ => return None,
    };
    let mut out = Vec::new();
    for ia in iface_addrs {
        let Some(ia_first) = ia.iter().next() else {
            continue;
        };
        let ia_code = match ia_first {
            Protocol::Ip4(_) => 4u8,
            Protocol::Ip6(_) => 6,
            _ => continue,
        };
        if ia_code != first_code {
            continue;
        }
        let mut joined = Multiaddr::empty();
        joined.push(ia_first);
        for p in &protos[1..] {
            joined.push(p.clone());
        }
        out.push(joined);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// How long the enumerated interface set stays valid.
const INTERFACE_ADDRS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// The enumerated interface set, refreshed at most once a minute.
static INTERFACE_ADDRS_CACHE: std::sync::Mutex<Option<(std::time::Instant, Vec<Multiaddr>)>> =
    std::sync::Mutex::new(None);

/// Return the enumerated interface set, refreshing it if stale.
pub(crate) fn cached_interface_multiaddrs() -> Vec<Multiaddr> {
    let now = std::time::Instant::now();
    let mut slot = INTERFACE_ADDRS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((at, addrs)) = slot.as_ref()
        && now.duration_since(*at) < INTERFACE_ADDRS_CACHE_TTL
    {
        return addrs.clone();
    }
    let addrs = interface_multiaddrs();
    *slot = Some((now, addrs.clone()));
    addrs
}

/// Every interface address, with link-local IPv6 filtered out.
///
/// Enumeration only reads the OS address table; it must not trigger gateway
/// probes (such as ARP lookups) because this runs on the actor thread. The
/// link-local IPv6 filter matches the address manager's contract; the OS
/// enumeration and `if_addrs::get_if_addrs` return addresses in system order.
fn interface_multiaddrs() -> Vec<Multiaddr> {
    // Enumeration fails only when the OS address listing fails; that yields
    // an empty vector here, so the loopback fallback covers both cases.
    let interfaces = match if_addrs::get_if_addrs() {
        Ok(interfaces) if !interfaces.is_empty() => interfaces,
        _ => {
            return vec![
                "/ip4/127.0.0.1".parse().expect("loopback"),
                "/ip6/::1".parse().expect("loopback"),
            ];
        }
    };
    let mut out = Vec::new();
    for iface in interfaces {
        match iface.addr {
            if_addrs::IfAddr::V4(v4) => {
                out.push(Multiaddr::empty().with(libp2p::multiaddr::Protocol::Ip4(v4.ip)));
            }
            if_addrs::IfAddr::V6(v6) => {
                if is_ip6_link_local(&v6.ip) {
                    continue;
                }
                out.push(Multiaddr::empty().with(libp2p::multiaddr::Protocol::Ip6(v6.ip)));
            }
        }
    }
    out
}

/// True for IPv6 link-local unicast **or** multicast, the filter applied to
/// the interface set.
fn is_ip6_link_local(v6: &std::net::Ipv6Addr) -> bool {
    let seg = v6.segments()[0];
    // Link-local unicast is `fe80::/10`; link-local multicast is any address
    // whose second byte has low nibble 2, not all of `ff00::/8`.
    (seg & 0xffc0) == 0xfe80 || (seg & 0xff0f) == 0xff02
}

/// Drop IP-based multiaddrs that are not globally routable, keeping those
/// without an IP or DNS component. This states the rule `get_dialable_addrs`
/// relies on.
#[allow(dead_code)]
pub(crate) fn filter_public_addrs(addrs: &[Multiaddr]) -> Vec<Multiaddr> {
    addrs
        .iter()
        .filter(|a| !has_ip_or_dns_component(a) || libp2p::autonat::v1::service::is_public_addr(a))
        .cloned()
        .collect()
}
