//! STUN Binding requests (RFC 5389), reduced to what address discovery needs.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::net::UdpSocket;

use crate::error::{Error, Result};

pub(crate) const MAGIC_COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const HEADER_LEN: usize = 20;

const TRANSACTION_LEN: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedAddr {
    pub ip: Ipv4Addr,
    pub port: u16,
}

pub(crate) fn binding_request(transaction: [u8; TRANSACTION_LEN]) -> [u8; HEADER_LEN] {
    let mut packet = [0u8; HEADER_LEN];
    packet[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    packet[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction);
    packet
}

pub fn parse_response(data: &[u8], transaction: [u8; TRANSACTION_LEN]) -> Result<MappedAddr> {
    if data.len() < HEADER_LEN {
        return Err(Error::Stun("response is shorter than the header"));
    }
    if u16::from_be_bytes([data[0], data[1]]) != BINDING_SUCCESS {
        return Err(Error::Stun("unexpected message type"));
    }
    if u32::from_be_bytes([data[4], data[5], data[6], data[7]]) != MAGIC_COOKIE {
        return Err(Error::Stun("invalid magic cookie"));
    }
    if data[8..20] != transaction {
        return Err(Error::Stun("transaction id mismatch"));
    }

    let length = u16::from_be_bytes([data[2], data[3]]) as usize;
    let end = HEADER_LEN
        .checked_add(length)
        .filter(|end| *end <= data.len())
        .ok_or(Error::Stun("truncated attribute list"))?;

    let mut mapped = None;
    let mut position = HEADER_LEN;
    while position + 4 <= end {
        let kind = u16::from_be_bytes([data[position], data[position + 1]]);
        let size = u16::from_be_bytes([data[position + 2], data[position + 3]]) as usize;
        position += 4;
        let value_end = position
            .checked_add(size)
            .filter(|value_end| *value_end <= end)
            .ok_or(Error::Stun("attribute overruns the message"))?;
        let value = &data[position..value_end];
        match kind {
            ATTR_XOR_MAPPED_ADDRESS => {
                if let Some(address) = parse_xor_mapped(value) {
                    return Ok(address);
                }
            }
            ATTR_MAPPED_ADDRESS if mapped.is_none() => {
                mapped = parse_mapped(value);
            }
            _ => {}
        }
        position = value_end + (4 - size % 4) % 4;
    }

    mapped.ok_or(Error::Stun("no mapped address in the response"))
}

fn parse_xor_mapped(value: &[u8]) -> Option<MappedAddr> {
    if value.len() < 8 || value[1] != 0x01 {
        return None;
    }
    let port = u16::from_be_bytes([value[2], value[3]]) ^ (MAGIC_COOKIE >> 16) as u16;
    let address = u32::from_be_bytes([value[4], value[5], value[6], value[7]]) ^ MAGIC_COOKIE;
    Some(MappedAddr {
        ip: Ipv4Addr::from(address),
        port,
    })
}

fn parse_mapped(value: &[u8]) -> Option<MappedAddr> {
    if value.len() < 8 || value[1] != 0x01 {
        return None;
    }
    Some(MappedAddr {
        ip: Ipv4Addr::new(value[4], value[5], value[6], value[7]),
        port: u16::from_be_bytes([value[2], value[3]]),
    })
}

/// Resolves the IPv4 endpoint of a STUN server.
pub(crate) async fn resolve_ipv4(server: &str) -> Result<SocketAddr> {
    tokio::net::lookup_host(server)
        .await
        .map_err(Error::Io)?
        .find(SocketAddr::is_ipv4)
        .ok_or(Error::Stun("the server has no IPv4 address"))
}

/// Sends one Binding request on an already-bound socket. The socket keeps its
/// mapping, which is what lets a caller probe several servers from one port.
/// Resolution and the reply share one timeout budget.
pub async fn query_on(socket: &UdpSocket, server: &str, timeout: Duration) -> Result<MappedAddr> {
    let deadline = tokio::time::Instant::now() + timeout;
    let resolved = tokio::time::timeout(timeout, resolve_ipv4(server))
        .await
        .map_err(|_| Error::Timeout("STUN resolve"))??;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    query_on_resolved(socket, resolved, remaining).await
}

pub(crate) async fn query_on_resolved(
    socket: &UdpSocket,
    resolved: SocketAddr,
    timeout: Duration,
) -> Result<MappedAddr> {
    let transaction: [u8; TRANSACTION_LEN] = rand::random();
    let request = binding_request(transaction);
    socket.send_to(&request, resolved).await?;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut buffer = [0u8; 1500];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Error::Timeout("STUN response"));
        }
        let (length, source) = tokio::time::timeout(remaining, socket.recv_from(&mut buffer))
            .await
            .map_err(|_| Error::Timeout("STUN response"))??;
        if source != resolved {
            continue;
        }
        match parse_response(&buffer[..length], transaction) {
            Ok(mapped) => return Ok(mapped),
            Err(Error::Stun("transaction id mismatch")) => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xor_response(transaction: [u8; 12], ip: Ipv4Addr, port: u16) -> Vec<u8> {
        let mut packet = vec![0u8; HEADER_LEN];
        packet[0..2].copy_from_slice(&BINDING_SUCCESS.to_be_bytes());
        packet[2..4].copy_from_slice(&12u16.to_be_bytes());
        packet[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
        packet[8..20].copy_from_slice(&transaction);
        packet.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        packet.extend_from_slice(&8u16.to_be_bytes());
        packet.push(0);
        packet.push(0x01);
        packet.extend_from_slice(&(port ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes());
        let octets = u32::from(ip) ^ MAGIC_COOKIE;
        packet.extend_from_slice(&octets.to_be_bytes());
        packet
    }

    #[test]
    fn parses_an_xor_mapped_address() {
        let transaction = [7u8; 12];
        let packet = xor_response(transaction, Ipv4Addr::new(203, 0, 113, 5), 40_000);
        assert_eq!(
            parse_response(&packet, transaction).unwrap(),
            MappedAddr {
                ip: Ipv4Addr::new(203, 0, 113, 5),
                port: 40_000
            }
        );
    }

    #[test]
    fn rejects_a_different_transaction() {
        let packet = xor_response([1u8; 12], Ipv4Addr::LOCALHOST, 1234);
        assert!(matches!(
            parse_response(&packet, [2u8; 12]),
            Err(Error::Stun("transaction id mismatch"))
        ));
    }

    #[test]
    fn rejects_truncated_and_wrong_type_responses() {
        assert!(parse_response(&[0u8; 4], [0u8; 12]).is_err());
        let mut packet = xor_response([0u8; 12], Ipv4Addr::LOCALHOST, 1);
        packet[0] = 0x02;
        assert!(parse_response(&packet, [0u8; 12]).is_err());
    }

    #[test]
    fn request_has_the_binding_type_and_cookie() {
        let request = binding_request([9u8; 12]);
        assert_eq!(&request[0..2], &BINDING_REQUEST.to_be_bytes());
        assert_eq!(&request[4..8], &MAGIC_COOKIE.to_be_bytes());
        assert_eq!(&request[8..20], &[9u8; 12]);
    }
}
