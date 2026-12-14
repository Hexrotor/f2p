//! UDP socket arrays, punch packets and the port window a peer should aim at.

use std::{net::SocketAddr, time::Duration};

use f2p_proto::signal::PortWindow;
use tokio::net::UdpSocket;

use crate::{
    error::{Error, Result},
    stun,
};

pub const PUNCH_MAGIC: [u8; 4] = [0xF2, 0x50, 0x48, 0x50];
pub const PUNCH_PACKET_SIZE: usize = 64;

/// Hard-symmetric socket array size. With 256 mapped sockets and 2048
/// distinct random probes from the cone side, a 65535-port space has about
/// `1 - exp(-256 * 2048 / 65535) = 99.97%` collision probability; 4096 probes
/// reach 99.99999%.
pub const SYM_TO_CONE_SOCKETS: usize = 256;
pub const BOTH_EASY_SOCKETS: usize = 25;
pub const EASY_PORT_OFFSET: i32 = 20;

pub const PUNCH_SEND_INTERVAL: Duration = Duration::from_millis(100);
pub const PUNCH_PULSE_INTERVAL: Duration = Duration::from_secs(1);
pub const PUNCH_TIMEOUT: Duration = Duration::from_secs(30);
pub const CONFIRM_DURATION: Duration = Duration::from_secs(1);
pub const CONFIRM_INTERVAL: Duration = Duration::from_millis(50);
pub const STUN_TIMEOUT: Duration = Duration::from_secs(3);

pub const DEFAULT_STUN_SERVERS: [&str; 3] = [
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
];

/// A 64-byte punch probe: magic, transaction id, zero padding.
pub fn make_punch_packet(transaction: u32) -> [u8; PUNCH_PACKET_SIZE] {
    let mut packet = [0u8; PUNCH_PACKET_SIZE];
    packet[0..4].copy_from_slice(&PUNCH_MAGIC);
    packet[4..8].copy_from_slice(&transaction.to_be_bytes());
    packet
}

pub fn parse_punch_packet(data: &[u8]) -> Option<u32> {
    if data.len() < 8 || data[0..4] != PUNCH_MAGIC {
        return None;
    }
    Some(u32::from_be_bytes([data[4], data[5], data[6], data[7]]))
}

/// A fixed set of UDP sockets bound before signaling, so their public
/// mappings can be predicted and communicated to the peer.
pub struct SocketArray {
    sockets: Vec<UdpSocket>,
}

impl SocketArray {
    pub async fn bind(count: usize) -> Result<Self> {
        let mut sockets = Vec::with_capacity(count);
        for _ in 0..count {
            sockets.push(UdpSocket::bind("0.0.0.0:0").await?);
        }
        Ok(Self { sockets })
    }

    /// Binds the array and learns the window its mappings will occupy on an
    /// endpoint-dependent NAT.
    pub async fn create_with_base(
        count: usize,
        server: &str,
        timeout: Duration,
    ) -> Result<(Self, PortWindow)> {
        if count < 2 {
            return Err(Error::Invalid("a socket array needs at least two sockets"));
        }
        let array = Self::bind(count).await?;
        let base = stun::query_on(&array.sockets[0], server, timeout)
            .await?
            .port;

        let second = stun::query_on(&array.sockets[1], server, timeout).await?;
        let step = second.port as i32 - base as i32;
        if step == 0 || step.abs() >= 100 {
            return Err(Error::Invalid(
                "NAT port allocation is not predictable enough for a window",
            ));
        }
        let window = window_from_probe(base, step, count);
        Ok((array, window))
    }

    pub fn sockets(&self) -> &[UdpSocket] {
        &self.sockets
    }

    pub async fn send_all(&self, packet: &[u8], target: SocketAddr) {
        for socket in &self.sockets {
            if let Err(error) = socket.send_to(packet, target).await {
                tracing::debug!(%target, %error, "punch send failed");
            }
        }
    }

    pub fn into_sockets(self) -> Vec<UdpSocket> {
        self.sockets
    }
}

/// Binds a single punch socket and learns its public mapping through STUN.
pub async fn create_punch_socket(
    server: &str,
    timeout: Duration,
) -> Result<(UdpSocket, stun::MappedAddr)> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    let mapped = stun::query_on(&socket, server, timeout).await?;
    Ok((socket, mapped))
}

/// Computes the port window from a fresh mapping base and the observed
/// allocation step. Two probe sockets already consumed the first two
/// mappings; the window starts at the third.
pub fn window_from_probe(base: u16, step: i32, count: usize) -> PortWindow {
    let step = if step == 0 { 1 } else { step };
    let count = count as i64;
    let base = base as i64;
    let step = step as i64;

    let (start, end) = if step < 0 {
        (base + 2 * step + step * (count - 1), base + 2 * step)
    } else {
        (base + 2 * step, base + 2 * step + count * step)
    };
    let start = start.clamp(1, 65_535);
    let end = end.clamp(1, 65_535).max(start);
    PortWindow {
        base: start as u16,
        count: (end - start + 1) as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punch_packets_carry_the_magic_and_transaction() {
        let packet = make_punch_packet(0x0102_0304);
        assert_eq!(&packet[0..4], &PUNCH_MAGIC);
        assert_eq!(parse_punch_packet(&packet), Some(0x0102_0304));
        assert_eq!(parse_punch_packet(&[0u8; 8]), None);
        assert_eq!(parse_punch_packet(&[0u8; 4]), None);
    }

    #[test]
    fn positive_steps_grow_forward() {
        let window = window_from_probe(50_000, 1, 25);
        assert_eq!(window.base, 50_002);
        assert_eq!(window.count, 26);
    }

    #[test]
    fn negative_steps_grow_backward() {
        let window = window_from_probe(50_000, -2, 25);
        assert_eq!(window.base, 49_948);
        assert_eq!(window.count, 49);
    }

    #[test]
    fn windows_are_clamped_to_valid_ports() {
        let window = window_from_probe(65_530, 10, 25);
        assert_eq!(window.base, 65_535);
        assert_eq!(window.count, 1);
        let window = window_from_probe(2, -10, 25);
        assert_eq!(window.base, 1);
        assert!(window.count >= 1);
    }
}
