//! UDP socket arrays, punch packets and the port window a peer should aim at.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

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

pub const DEFAULT_STUN_SERVERS: [&str; 6] = [
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.hitv.com:3478",
];

/// A 64-byte punch probe: magic, transaction id, target port, zero padding.
///
/// The target port occupies bytes 8..10; a zero target (the legacy unmarked
/// form) is ignored by receivers that have a rendezvous port configured, so
/// current senders use the target-marked form.
pub fn make_punch_packet(transaction: u32) -> [u8; PUNCH_PACKET_SIZE] {
    let mut packet = [0u8; PUNCH_PACKET_SIZE];
    packet[0..4].copy_from_slice(&PUNCH_MAGIC);
    packet[4..8].copy_from_slice(&transaction.to_be_bytes());
    packet
}

pub(crate) fn make_punch_packet_to(transaction: u32, target_port: u16) -> [u8; PUNCH_PACKET_SIZE] {
    let mut packet = make_punch_packet(transaction);
    packet[8..10].copy_from_slice(&target_port.to_be_bytes());
    packet
}

pub fn parse_punch_packet(data: &[u8]) -> Option<u32> {
    if data.len() < 8 || data[0..4] != PUNCH_MAGIC {
        return None;
    }
    Some(u32::from_be_bytes([data[4], data[5], data[6], data[7]]))
}

pub(crate) fn punch_target_port(data: &[u8]) -> u16 {
    if data.len() < 10 {
        return 0;
    }
    u16::from_be_bytes([data[8], data[9]])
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
    /// endpoint-dependent NAT. `timeout` bounds resolution and all three
    /// probes together. `incremental` must match the direction reported by NAT
    /// detection; a mismatch means the allocation is not predictable.
    pub async fn create_with_base(
        count: usize,
        server: &str,
        timeout: Duration,
        incremental: bool,
    ) -> Result<(Self, PortWindow, Ipv4Addr)> {
        if count != BOTH_EASY_SOCKETS {
            return Err(Error::Invalid(
                "an easy-symmetric socket array needs 25 sockets",
            ));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let resolve_timeout = timeout.min(Duration::from_secs(1));
        let endpoint = tokio::time::timeout(resolve_timeout, stun::resolve_ipv4(server))
            .await
            .map_err(|_| Error::Timeout("STUN resolve"))??;
        let mut probe_ports = [0u16; 3];
        let mut public_ip = None;
        for (index, port) in probe_ports.iter_mut().enumerate() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Error::Timeout("STUN array probe"));
            }
            let per_probe = remaining / (3 - index) as u32;
            if per_probe.is_zero() {
                return Err(Error::Timeout("STUN array probe"));
            }
            let probe = UdpSocket::bind("0.0.0.0:0").await?;
            let mapped = stun::query_on_resolved(&probe, endpoint, per_probe).await?;
            match public_ip {
                None => public_ip = Some(mapped.ip),
                Some(ip) if ip != mapped.ip => {
                    return Err(Error::Invalid(
                        "NAT public address differs across socket-array probes",
                    ));
                }
                Some(_) => {}
            }
            *port = mapped.port;
        }
        let Some(public_ip) = public_ip else {
            return Err(Error::Invalid(
                "socket-array probes did not report a public address",
            ));
        };
        let [base, second, third] = probe_ports;
        let step = allocation_step(base, second, third, incremental)?;
        let window = window_from_probe(base, step, count);
        if window.is_none() {
            return Err(Error::Invalid(
                "predicted NAT port window is outside the valid port range",
            ));
        }
        let array = Self::bind(count).await?;
        tracing::debug!(
            sockets = count,
            base,
            second,
            third,
            public_ip = %public_ip,
            step,
            incremental,
            window = ?window,
            "STUN probed socket array"
        );
        Ok((array, window, public_ip))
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

/// Validates three consecutive probe mappings and returns their allocation
/// step. The sign must agree with the NAT type detected earlier.
fn allocation_step(base: u16, second: u16, third: u16, incremental: bool) -> Result<i32> {
    let step = second as i32 - base as i32;
    if step == 0 || step.abs() >= 100 || third as i32 - second as i32 != step {
        return Err(Error::Invalid(
            "NAT port allocation is not predictable enough for a window",
        ));
    }
    if (step > 0) != incremental {
        return Err(Error::Invalid(
            "NAT port allocation changed direction from the detected NAT type",
        ));
    }
    Ok(step)
}

/// Computes the port window from a fresh mapping base and the observed
/// allocation step. Three probe sockets already consumed the first three
/// mappings; the 25 punch sockets take the next 25 mappings. The window spans
/// from the first to the last of those allocations, so its width is
/// `24 * |step| + 1`; `peer_ports` reconstructs the 25 allocated positions.
pub fn window_from_probe(base: u16, step: i32, count: usize) -> PortWindow {
    if count != BOTH_EASY_SOCKETS || step == 0 || step.abs() >= 100 {
        return PortWindow::NONE;
    }
    let count = count as i64;
    let base = base as i64;
    let step = step as i64;
    let first = base + 3 * step;
    let last = base + (3 + count - 1) * step;
    let (start, end) = if first <= last {
        (first, last)
    } else {
        (last, first)
    };
    if start < 1 || end > 65_535 {
        return PortWindow::NONE;
    }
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
        assert_eq!(punch_target_port(&packet), 0);
        let packet = make_punch_packet_to(0x0102_0304, 40_000);
        assert_eq!(parse_punch_packet(&packet), Some(0x0102_0304));
        assert_eq!(punch_target_port(&packet), 40_000);
        assert_eq!(parse_punch_packet(&[0u8; 8]), None);
        assert_eq!(parse_punch_packet(&[0u8; 4]), None);
    }

    #[test]
    fn positive_steps_grow_forward() {
        let window = window_from_probe(50_000, 1, 25);
        assert_eq!(window.base, 50_003);
        assert_eq!(window.count, 25);
    }

    #[test]
    fn negative_steps_grow_backward() {
        let window = window_from_probe(50_000, -2, 25);
        assert_eq!(window.base, 49_946);
        assert_eq!(window.count, 49);
    }

    #[test]
    fn high_boundary_windows_do_not_include_phantom_ports() {
        let window = window_from_probe(62_764, 99, 25);
        assert_eq!(window.base, 63_061);
        assert_eq!(window.count, 24 * 99 + 1);
        assert_eq!(window.base as u32 + window.count as u32 - 1, 65_437);
    }

    #[test]
    fn allocation_step_checks_regularity_and_direction() {
        assert_eq!(allocation_step(50_000, 50_002, 50_004, true).unwrap(), 2);
        assert_eq!(allocation_step(50_000, 49_998, 49_996, false).unwrap(), -2);
        assert!(allocation_step(50_000, 50_002, 50_004, false).is_err());
        assert!(allocation_step(50_000, 49_998, 49_996, true).is_err());
        assert!(allocation_step(50_000, 50_002, 50_005, true).is_err());
        assert!(allocation_step(50_000, 50_000, 50_002, true).is_err());
    }

    #[test]
    fn windows_outside_the_valid_range_are_rejected() {
        assert_eq!(window_from_probe(65_530, 10, 25), PortWindow::NONE);
        assert_eq!(window_from_probe(2, -10, 25), PortWindow::NONE);
        assert_eq!(window_from_probe(50_000, 0, 25), PortWindow::NONE);
        assert_eq!(window_from_probe(50_000, 100, 25), PortWindow::NONE);
        assert_eq!(window_from_probe(50_000, 1, 24), PortWindow::NONE);
    }
}
