//! NAT classification from STUN observations.

use std::{
    collections::HashSet,
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use f2p_proto::signal::NatType;
use tokio::net::UdpSocket;

use crate::{
    error::{Error, Result},
    stun::{self, MappedAddr},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NatInfo {
    pub nat_type: NatType,
    pub public_ip: Ipv4Addr,
    pub public_port: u16,
}

/// Queries the configured servers from one socket, then probes the first
/// responding server from fresh sockets to learn the allocation step. The
/// whole call is bounded by twice `timeout`. When fewer than two samples have
/// been collected, initial queries and retries may use the full budget; once
/// two samples exist, extra endpoints may use only the first half, keeping the
/// second half for fresh allocation probes. Each STUN exchange uses at most
/// one second (extra endpoints at most 500 ms) so unreachable servers cannot
/// consume the budget serially.
pub async fn detect(servers: &[String], timeout: Duration) -> Result<NatInfo> {
    if servers.len() < 2 {
        return Err(Error::Invalid("at least two STUN servers are required"));
    }

    let started = Instant::now();
    let deadline = started + timeout.saturating_mul(2);
    let sample_deadline = started + timeout;
    let query_cap = timeout.min(Duration::from_secs(1));
    let extra_cap = query_cap.min(Duration::from_millis(500));
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let mut samples: Vec<(usize, String, std::net::SocketAddr, MappedAddr)> = Vec::new();
    let mut failed: Vec<(usize, String, std::net::SocketAddr)> = Vec::new();
    let mut attempted = HashSet::new();
    let mut unprobed_endpoints = false;
    for (server_index, server) in servers.iter().enumerate() {
        let is_extra = samples.len() >= 2;
        let phase_deadline = if is_extra { sample_deadline } else { deadline };
        let remaining = phase_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            unprobed_endpoints = true;
            break;
        }
        let cap = if is_extra { extra_cap } else { query_cap };
        let truncated_resolve = remaining < cap;
        let endpoint =
            match tokio::time::timeout(cap.min(remaining), stun::resolve_ipv4(server)).await {
                Ok(Ok(endpoint)) => endpoint,
                Ok(Err(error)) => {
                    tracing::debug!(server = %server, %error, "STUN resolve failed");
                    continue;
                }
                Err(_) => {
                    tracing::debug!(server = %server, "STUN resolve timed out");
                    if truncated_resolve {
                        unprobed_endpoints = true;
                    }
                    continue;
                }
            };
        if !attempted.insert(endpoint) {
            tracing::debug!(
                server = %server,
                endpoint = %endpoint,
                "STUN endpoint already queried"
            );
            continue;
        }
        let remaining = phase_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            unprobed_endpoints = true;
            break;
        }
        let truncated_query = remaining < cap;
        let query_timeout = cap.min(remaining);
        match stun::query_on_resolved(&socket, endpoint, query_timeout).await {
            Ok(mapped) => {
                tracing::debug!(
                    server = %server,
                    endpoint = %endpoint,
                    mapped = %format!("{}:{}", mapped.ip, mapped.port),
                    "STUN sample"
                );
                samples.push((server_index, server.clone(), endpoint, mapped));
                if samples.len() >= 2 {
                    let unique_ips = samples
                        .iter()
                        .map(|(_, _, _, mapped)| mapped.ip)
                        .collect::<HashSet<_>>();
                    if unique_ips.len() > 1 {
                        break;
                    }
                }
            }
            Err(error) => {
                if truncated_query {
                    unprobed_endpoints = true;
                }
                tracing::debug!(server = %server, endpoint = %endpoint, %error, "STUN query failed");
                failed.push((server_index, server.clone(), endpoint));
            }
        }
    }
    if samples.len() < 2 {
        for (server_index, server, endpoint) in failed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                unprobed_endpoints = true;
                break;
            }
            let truncated = remaining < query_cap;
            let query_timeout = query_cap.min(remaining);
            match stun::query_on_resolved(&socket, endpoint, query_timeout).await {
                Ok(mapped) => {
                    tracing::debug!(
                        server = %server,
                        endpoint = %endpoint,
                        mapped = %format!("{}:{}", mapped.ip, mapped.port),
                        retry = true,
                        "STUN sample"
                    );
                    samples.push((server_index, server, endpoint, mapped));
                    if samples.len() >= 2 {
                        break;
                    }
                }
                Err(error) => {
                    if truncated {
                        unprobed_endpoints = true;
                    }
                    tracing::debug!(server = %server, endpoint = %endpoint, %error, retry = true, "STUN query failed");
                }
            }
        }
    }
    if samples.len() < 2 {
        return Err(Error::Stun(
            "fewer than two distinct STUN endpoints answered",
        ));
    }

    samples.sort_by_key(|sample| sample.0);
    let first = samples[0].3;
    let first_server = samples[0].1.clone();
    let first_endpoint = samples[0].2;
    let mut unique_ips = samples
        .iter()
        .map(|(_, _, _, mapped)| mapped.ip)
        .collect::<HashSet<_>>();
    let ports = samples
        .iter()
        .map(|(_, _, _, mapped)| mapped.port)
        .collect::<Vec<_>>();

    let mut info = NatInfo {
        nat_type: NatType::Unknown,
        public_ip: first.ip,
        public_port: first.port,
    };

    if unique_ips.len() > 1 {
        info.nat_type = NatType::SymmetricHard;
        tracing::debug!(
            nat = ?info.nat_type,
            public = %format!("{}:{}", info.public_ip, info.public_port),
            endpoints = samples.len(),
            "NAT classified"
        );
        return Ok(info);
    }
    if ports.iter().all(|port| *port == ports[0]) {
        // If the budget ended before every endpoint was tried, equal ports
        // could still hide another exit IP; stay conservative.
        info.nat_type = if unprobed_endpoints {
            NatType::SymmetricHard
        } else {
            NatType::Cone
        };
        tracing::debug!(
            nat = ?info.nat_type,
            public = %format!("{}:{}", info.public_ip, info.public_port),
            endpoints = samples.len(),
            unprobed = unprobed_endpoints,
            "NAT classified"
        );
        return Ok(info);
    }

    // The shared socket may have queried several destinations; every sent
    // datagram consumes an allocation on endpoint-dependent NATs even when
    // that destination never answers. Fresh sockets each query only one
    // destination, so their allocations are consecutive and are the only
    // ports used to judge the allocation step. A failed fresh probe is
    // retried on the same socket so the retry reuses its existing mapping.
    let mut probe_ports = Vec::with_capacity(3);
    let mut probe_failures = 0usize;
    while probe_ports.len() < 3 && probe_failures < 3 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let probe = UdpSocket::bind("0.0.0.0:0").await?;
        let mut mapped = None;
        for attempt in 0..2 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let query_timeout = query_cap.min(remaining);
            match stun::query_on_resolved(&probe, first_endpoint, query_timeout).await {
                Ok(value) => {
                    mapped = Some(value);
                    break;
                }
                Err(error) => {
                    tracing::debug!(
                        server = %first_server,
                        endpoint = %first_endpoint,
                        %error,
                        attempt,
                        "NAT allocation probe failed"
                    );
                }
            }
        }
        match mapped {
            Some(mapped) => {
                tracing::debug!(
                    server = %first_server,
                    endpoint = %first_endpoint,
                    mapped = %format!("{}:{}", mapped.ip, mapped.port),
                    probe = probe_ports.len(),
                    "NAT allocation probe"
                );
                unique_ips.insert(mapped.ip);
                probe_ports.push(mapped.port);
                if unique_ips.len() > 1 {
                    break;
                }
            }
            None => probe_failures += 1,
        }
    }

    info.nat_type =
        if probe_ports.len() >= 2 && probe_ports.iter().all(|port| *port == probe_ports[0]) {
            // The shared socket observed endpoint dependence, so equal probe
            // ports are ambiguous at best; classify conservatively as hard.
            NatType::SymmetricHard
        } else {
            classify(unique_ips.len(), &probe_ports)
        };
    if matches!(
        info.nat_type,
        NatType::SymmetricEasyInc | NatType::SymmetricEasyDec
    ) {
        info.public_port = *probe_ports.last().unwrap_or(&info.public_port);
    }
    tracing::debug!(
        nat = ?info.nat_type,
        public = %format!("{}:{}", info.public_ip, info.public_port),
        endpoints = samples.len(),
        ports = ?probe_ports,
        "NAT classified"
    );
    Ok(info)
}

/// Classifies endpoint-dependent mappings from consecutive public ports.
///
/// "Easy" allocation requires at least three allocations with one constant
/// small step across every consecutive pair. Mobile CGNAT pools interleave
/// allocations from other sockets, producing irregular gaps; those are hard
/// symmetric and must use the birthday-style probe instead of a port window.
pub fn classify(unique_ips: usize, ports: &[u16]) -> NatType {
    if unique_ips > 1 {
        return NatType::SymmetricHard;
    }
    if ports.len() >= 2 && ports.iter().all(|port| *port == ports[0]) {
        return NatType::Cone;
    }
    if ports.len() < 3 {
        return NatType::SymmetricHard;
    }

    let mut step = 0i32;
    for pair in ports.windows(2) {
        let delta = pair[1] as i32 - pair[0] as i32;
        if delta == 0 {
            return NatType::SymmetricHard;
        }
        if step == 0 {
            step = delta;
        } else if delta != step {
            return NatType::SymmetricHard;
        }
    }

    if step > 0 && step < 100 {
        NatType::SymmetricEasyInc
    } else if step < 0 && step > -100 {
        NatType::SymmetricEasyDec
    } else {
        NatType::SymmetricHard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stun::MAGIC_COOKIE;
    use std::net::SocketAddr;

    async fn stun_server_with_ip<F>(offset: i32, mut ip_for: F) -> SocketAddr
    where
        F: FnMut(usize) -> Ipv4Addr + Send + 'static,
    {
        let socket = crate::test_support::bind_loopback().await;
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1500];
            let mut calls = 0usize;
            loop {
                let Ok((length, peer)) = socket.recv_from(&mut buffer).await else {
                    return;
                };
                if length < 20 {
                    continue;
                }
                let transaction = &buffer[8..20];
                let mapped_port = (peer.port() as i32 + offset).clamp(1, 65_535) as u16;
                let mapped_ip = ip_for(calls);
                calls += 1;
                let mut response = vec![0u8; 20];
                response[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
                response[2..4].copy_from_slice(&12u16.to_be_bytes());
                response[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
                response[8..20].copy_from_slice(transaction);
                response.extend_from_slice(&0x0020u16.to_be_bytes());
                response.extend_from_slice(&8u16.to_be_bytes());
                response.push(0);
                response.push(0x01);
                response
                    .extend_from_slice(&(mapped_port ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes());
                response.extend_from_slice(&(u32::from(mapped_ip) ^ MAGIC_COOKIE).to_be_bytes());
                let _ = socket.send_to(&response, peer).await;
            }
        });
        address
    }

    async fn stun_server(offset: i32) -> SocketAddr {
        stun_server_with_ip(offset, |_| Ipv4Addr::LOCALHOST).await
    }

    async fn stun_server_dropping_first(offset: i32) -> SocketAddr {
        let socket = crate::test_support::bind_loopback().await;
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1500];
            let mut calls = 0usize;
            loop {
                let Ok((length, peer)) = socket.recv_from(&mut buffer).await else {
                    return;
                };
                if length < 20 {
                    continue;
                }
                calls += 1;
                if calls == 1 {
                    continue;
                }
                let transaction = &buffer[8..20];
                let mapped_port = (peer.port() as i32 + offset).clamp(1, 65_535) as u16;
                let mut response = vec![0u8; 20];
                response[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
                response[2..4].copy_from_slice(&12u16.to_be_bytes());
                response[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
                response[8..20].copy_from_slice(transaction);
                response.extend_from_slice(&0x0020u16.to_be_bytes());
                response.extend_from_slice(&8u16.to_be_bytes());
                response.push(0);
                response.push(0x01);
                response
                    .extend_from_slice(&(mapped_port ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes());
                response.extend_from_slice(
                    &(u32::from(Ipv4Addr::LOCALHOST) ^ MAGIC_COOKIE).to_be_bytes(),
                );
                let _ = socket.send_to(&response, peer).await;
            }
        });
        address
    }

    fn stun_response(transaction: &[u8], mapped_ip: Ipv4Addr, mapped_port: u16) -> Vec<u8> {
        let mut response = vec![0u8; 20];
        response[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
        response[2..4].copy_from_slice(&12u16.to_be_bytes());
        response[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
        response[8..20].copy_from_slice(transaction);
        response.extend_from_slice(&0x0020u16.to_be_bytes());
        response.extend_from_slice(&8u16.to_be_bytes());
        response.push(0);
        response.push(0x01);
        response.extend_from_slice(&(mapped_port ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes());
        response.extend_from_slice(&(u32::from(mapped_ip) ^ MAGIC_COOKIE).to_be_bytes());
        response
    }

    async fn scripted_stun_server(responses: Vec<Option<(Ipv4Addr, u16)>>) -> SocketAddr {
        let socket = crate::test_support::bind_loopback().await;
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1500];
            let mut calls = 0usize;
            loop {
                let Ok((length, peer)) = socket.recv_from(&mut buffer).await else {
                    return;
                };
                if length < 20 {
                    continue;
                }
                let response = responses.get(calls).copied().flatten();
                calls += 1;
                if let Some((ip, port)) = response {
                    let packet = stun_response(&buffer[8..20], ip, port);
                    let _ = socket.send_to(&packet, peer).await;
                }
            }
        });
        address
    }

    async fn silent_stun_server() -> SocketAddr {
        let socket = crate::test_support::bind_loopback().await;
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1500];
            while socket.recv_from(&mut buffer).await.is_ok() {}
        });
        address
    }

    #[tokio::test]
    async fn detects_a_cone_mapping_from_two_stun_servers() {
        let first = stun_server(0).await;
        let second = stun_server(0).await;
        let info = detect(
            &[first.to_string(), second.to_string()],
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::Cone);
        assert_eq!(info.public_ip, Ipv4Addr::LOCALHOST);
        assert_ne!(info.public_port, 0);
    }

    #[tokio::test]
    async fn duplicate_endpoints_are_queried_once() {
        let first = stun_server(0).await;
        let second = stun_server(0).await;
        let servers = vec![first.to_string(), first.to_string(), second.to_string()];
        let info = detect(&servers, Duration::from_secs(1)).await.unwrap();
        assert_eq!(info.nat_type, NatType::Cone);

        let error = detect(
            &[first.to_string(), first.to_string()],
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Stun(_)));
    }

    #[tokio::test]
    async fn a_failed_endpoint_is_retried_once() {
        let flaky = stun_server_dropping_first(0).await;
        let good = stun_server(0).await;
        let info = detect(
            &[flaky.to_string(), good.to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::Cone);
    }

    #[tokio::test]
    async fn resolve_failures_do_not_count_as_samples() {
        let good = stun_server(0).await;
        let error = detect(
            &["127.0.0.1:notaport".to_string(), good.to_string()],
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Stun(_)));
    }

    #[tokio::test]
    async fn multiple_public_ips_win_over_equal_ports() {
        let first = stun_server_with_ip(0, |_| Ipv4Addr::LOCALHOST).await;
        let second = stun_server_with_ip(0, |_| Ipv4Addr::new(127, 0, 0, 2)).await;
        let info = detect(
            &[first.to_string(), second.to_string()],
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricHard);
    }

    #[tokio::test]
    async fn dead_extra_endpoints_do_not_hide_a_later_multi_exit_ip() {
        let first = scripted_stun_server(vec![
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            Some((Ipv4Addr::LOCALHOST, 40_002)),
            Some((Ipv4Addr::LOCALHOST, 40_003)),
            Some((Ipv4Addr::LOCALHOST, 40_004)),
        ])
        .await;
        let second = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_001))]).await;
        let dead_one = silent_stun_server().await;
        let dead_two = silent_stun_server().await;
        let dead_three = silent_stun_server().await;
        let other_exit =
            scripted_stun_server(vec![Some((Ipv4Addr::new(127, 0, 0, 2), 40_005))]).await;
        let info = detect(
            &[
                first.to_string(),
                second.to_string(),
                dead_one.to_string(),
                dead_two.to_string(),
                dead_three.to_string(),
                other_exit.to_string(),
            ],
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricHard);
    }

    #[tokio::test]
    async fn initial_samples_can_use_the_whole_budget() {
        let dead_one = silent_stun_server().await;
        let dead_two = silent_stun_server().await;
        let first = stun_server(0).await;
        let second = stun_server(0).await;
        let info = detect(
            &[
                dead_one.to_string(),
                dead_two.to_string(),
                first.to_string(),
                second.to_string(),
            ],
            Duration::from_millis(1500),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::Cone);
    }

    #[tokio::test]
    async fn budget_exhausted_before_all_endpoints_is_conservative() {
        let first = stun_server(0).await;
        let second = stun_server(0).await;
        let dead_one = silent_stun_server().await;
        let dead_two = silent_stun_server().await;
        let unprobed = silent_stun_server().await;
        let info = detect(
            &[
                first.to_string(),
                second.to_string(),
                dead_one.to_string(),
                dead_two.to_string(),
                unprobed.to_string(),
            ],
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricHard);
    }

    #[tokio::test]
    async fn an_extra_endpoint_with_a_different_ip_is_checked() {
        let first = stun_server(0).await;
        let second = stun_server(0).await;
        let third = stun_server_with_ip(0, |_| Ipv4Addr::new(127, 0, 0, 2)).await;
        let info = detect(
            &[first.to_string(), second.to_string(), third.to_string()],
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricHard);
    }

    #[tokio::test]
    async fn easy_symmetric_allocations_are_detected_in_both_directions() {
        let first = scripted_stun_server(vec![
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            Some((Ipv4Addr::LOCALHOST, 40_002)),
            Some((Ipv4Addr::LOCALHOST, 40_003)),
            Some((Ipv4Addr::LOCALHOST, 40_004)),
        ])
        .await;
        let second = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_001))]).await;
        let info = detect(
            &[first.to_string(), second.to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricEasyInc);
        assert_eq!(info.public_port, 40_004);

        let first = scripted_stun_server(vec![
            Some((Ipv4Addr::LOCALHOST, 40_003)),
            Some((Ipv4Addr::LOCALHOST, 40_001)),
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            Some((Ipv4Addr::LOCALHOST, 39_999)),
        ])
        .await;
        let second = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_002))]).await;
        let info = detect(
            &[first.to_string(), second.to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricEasyDec);
        assert_eq!(info.public_port, 39_999);
    }

    #[tokio::test]
    async fn failed_shared_queries_do_not_create_false_hard_symmetric() {
        // Shared socket: 40_000, 40_001, then a silent extra endpoint consumes
        // allocation 40_002. Fresh probes are consecutive again at 40_003+.
        let first = scripted_stun_server(vec![
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            Some((Ipv4Addr::LOCALHOST, 40_003)),
            Some((Ipv4Addr::LOCALHOST, 40_004)),
            Some((Ipv4Addr::LOCALHOST, 40_005)),
        ])
        .await;
        let second = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_001))]).await;
        let extra = silent_stun_server().await;
        let info = detect(
            &[first.to_string(), second.to_string(), extra.to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricEasyInc);
        assert_eq!(info.public_port, 40_005);
    }

    #[tokio::test]
    async fn probe_mappings_from_a_different_ip_are_hard_symmetric() {
        let first = scripted_stun_server(vec![
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            Some((Ipv4Addr::new(127, 0, 0, 2), 40_002)),
            Some((Ipv4Addr::new(127, 0, 0, 2), 40_003)),
            Some((Ipv4Addr::new(127, 0, 0, 2), 40_004)),
        ])
        .await;
        let second = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_001))]).await;
        let info = detect(
            &[first.to_string(), second.to_string()],
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricHard);
    }

    #[tokio::test]
    async fn a_lost_allocation_probe_is_retried() {
        let first = scripted_stun_server(vec![
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            None,
            Some((Ipv4Addr::LOCALHOST, 40_002)),
            Some((Ipv4Addr::LOCALHOST, 40_003)),
            Some((Ipv4Addr::LOCALHOST, 40_004)),
        ])
        .await;
        let second = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_001))]).await;
        let info = detect(
            &[first.to_string(), second.to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricEasyInc);
        assert_eq!(info.public_port, 40_004);
    }

    #[tokio::test]
    async fn retried_samples_keep_server_order() {
        let flaky = scripted_stun_server(vec![
            None,
            Some((Ipv4Addr::LOCALHOST, 40_000)),
            Some((Ipv4Addr::LOCALHOST, 40_002)),
            Some((Ipv4Addr::LOCALHOST, 40_003)),
            Some((Ipv4Addr::LOCALHOST, 40_004)),
        ])
        .await;
        let good = scripted_stun_server(vec![Some((Ipv4Addr::LOCALHOST, 40_001))]).await;
        let info = detect(
            &[flaky.to_string(), good.to_string()],
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(info.nat_type, NatType::SymmetricEasyInc);
        assert_eq!(info.public_port, 40_004);
    }

    #[tokio::test]
    async fn detection_is_bounded_by_its_overall_budget() {
        let dead_one = silent_stun_server().await;
        let dead_two = silent_stun_server().await;
        let dead_three = silent_stun_server().await;
        let servers = vec![
            dead_one.to_string(),
            dead_two.to_string(),
            dead_three.to_string(),
        ];
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_millis(2000),
            detect(&servers, Duration::from_millis(200)),
        )
        .await;
        assert!(matches!(result, Ok(Err(Error::Stun(_)))));
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    #[test]
    fn stable_mapping_is_cone() {
        assert_eq!(classify(1, &[40_000, 40_000, 40_000]), NatType::Cone);
    }

    #[test]
    fn multiple_public_ips_are_hard_symmetric() {
        assert_eq!(
            classify(2, &[40_000, 40_001, 40_002]),
            NatType::SymmetricHard
        );
        assert_eq!(
            classify(2, &[40_000, 40_000, 40_000]),
            NatType::SymmetricHard
        );
    }

    #[test]
    fn small_positive_and_negative_steps_are_easy_symmetric() {
        assert_eq!(
            classify(1, &[40_000, 40_002, 40_004]),
            NatType::SymmetricEasyInc
        );
        assert_eq!(
            classify(1, &[40_000, 39_998, 39_996]),
            NatType::SymmetricEasyDec
        );
    }

    #[test]
    fn a_large_or_missing_step_is_hard_symmetric() {
        assert_eq!(
            classify(1, &[40_000, 50_000, 60_000]),
            NatType::SymmetricHard
        );
        assert_eq!(classify(1, &[40_000]), NatType::SymmetricHard);
    }

    #[test]
    fn uneven_or_short_allocations_are_hard_symmetric() {
        assert_eq!(
            classify(1, &[50_548, 50_557, 50_561]),
            NatType::SymmetricHard
        );
        assert_eq!(
            classify(1, &[50_664, 50_666, 50_667, 50_670]),
            NatType::SymmetricHard
        );
        assert_eq!(classify(1, &[40_000, 40_002]), NatType::SymmetricHard);
    }
}
