//! NAT classification from STUN observations.

use std::{collections::HashSet, net::Ipv4Addr, time::Duration};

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
/// responding server from fresh sockets to learn the allocation step.
pub async fn detect(servers: &[String], timeout: Duration) -> Result<NatInfo> {
    if servers.len() < 2 {
        return Err(Error::Invalid("at least two STUN servers are required"));
    }

    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let mut samples = Vec::new();
    for server in servers {
        match stun::query_on(&socket, server, timeout).await {
            Ok(mapped) => samples.push((server.clone(), mapped)),
            Err(error) => tracing::debug!(server, %error, "STUN query failed"),
        }
    }
    let Some((first_server, first)) = samples.first() else {
        return Err(Error::Stun("no STUN server answered"));
    };
    let first_server = first_server.clone();
    let first = *first;
    if samples.len() < 2 {
        return Err(Error::Stun("fewer than two STUN servers answered"));
    }

    let unique_ips = samples
        .iter()
        .map(|(_, mapped)| mapped.ip)
        .collect::<HashSet<_>>();
    let ports = samples
        .iter()
        .map(|(_, mapped)| mapped.port)
        .collect::<Vec<_>>();

    let mut info = NatInfo {
        nat_type: NatType::Unknown,
        public_ip: first.ip,
        public_port: first.port,
    };

    if ports.iter().all(|port| *port == ports[0]) {
        info.nat_type = NatType::Cone;
        return Ok(info);
    }
    if unique_ips.len() > 1 {
        info.nat_type = NatType::SymmetricHard;
        return Ok(info);
    }

    let mut probe_ports = vec![first.port];
    for _ in 0..2 {
        let probe = UdpSocket::bind("0.0.0.0:0").await?;
        match stun::query_on(&probe, &first_server, timeout).await {
            Ok(MappedAddr { port, .. }) => probe_ports.push(port),
            Err(error) => {
                tracing::debug!(%error, "NAT allocation probe failed");
                break;
            }
        }
    }

    info.nat_type = classify(unique_ips.len(), &probe_ports);
    if matches!(
        info.nat_type,
        NatType::SymmetricEasyInc | NatType::SymmetricEasyDec
    ) {
        info.public_port = *probe_ports.last().unwrap_or(&info.public_port);
    }
    Ok(info)
}

/// Classifies endpoint-dependent mappings from consecutive public ports.
pub fn classify(unique_ips: usize, ports: &[u16]) -> NatType {
    if ports.len() >= 2 && ports.iter().all(|port| *port == ports[0]) {
        return NatType::Cone;
    }
    if unique_ips > 1 {
        return NatType::SymmetricHard;
    }

    let mut step = 0i32;
    for pair in ports.windows(2) {
        let delta = pair[1] as i32 - pair[0] as i32;
        if delta != 0 && (step == 0 || delta.abs() < step.abs()) {
            step = delta;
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
    use tokio::net::UdpSocket;

    async fn stun_server(offset: i32) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1500];
            loop {
                let Ok((length, peer)) = socket.recv_from(&mut buffer).await else {
                    return;
                };
                if length < 20 {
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
                let ip = match peer.ip() {
                    std::net::IpAddr::V4(ip) => ip,
                    _ => continue,
                };
                response.extend_from_slice(&(u32::from(ip) ^ MAGIC_COOKIE).to_be_bytes());
                let _ = socket.send_to(&response, peer).await;
            }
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
}
