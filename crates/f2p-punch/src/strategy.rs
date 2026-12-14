//! UDP punch strategies.
//!
//! All strategies exchange the same 64-byte packet and accept only a matching
//! transaction id from the expected address. A successful strategy returns the
//! socket that received the peer's packet; that socket becomes the QUIC
//! transport and every other socket in an array is closed.

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use f2p_proto::signal::PortWindow;
use futures::{StreamExt, stream::FuturesUnordered};
use tokio::{
    net::UdpSocket,
    sync::Semaphore,
    time::{Instant, sleep, timeout, timeout_at},
};

use crate::{
    error::{Error, Result},
    socket::{
        CONFIRM_DURATION, CONFIRM_INTERVAL, EASY_PORT_OFFSET, PUNCH_PULSE_INTERVAL,
        PUNCH_SEND_INTERVAL, SYM_TO_CONE_SOCKETS, SocketArray, make_punch_packet,
        parse_punch_packet,
    },
};

pub struct PunchedSocket {
    pub socket: UdpSocket,
    pub remote: SocketAddr,
}

/// A peer may not make one punch sweep the whole port space. Easy-symmetric
/// windows are normally 25-50 ports; anything beyond this is hostile or
/// misclassified.
pub const MAX_PUNCH_TARGETS: usize = 64;
/// Hard cap on probe datagrams sent by one punch request. The final
/// confirmation burst is separate and bounded by `CONFIRM_DURATION`.
pub const MAX_PUNCH_DATAGRAMS: usize = 4096;
/// Relayed requests keep a bounded send budget; 2048 probes with 256 sockets
/// reach about 99.97% coverage, while the direct 4096 budget reaches 99.99999%.
pub const RELAYED_PUNCH_DATAGRAMS: usize = 2048;
const BIRTHDAY_MAX_PROBES: usize = 4096;
/// 200 probes/second per socket; paced to avoid NAT burst limits and IDS trips.
const PROBE_INTERVAL: Duration = Duration::from_millis(5);
/// A known easy-symmetric window is exact; repeat bounded sweeps rather than
/// spending the full datagram budget on a long flood.
const WINDOW_SWEEPS: usize = 16;
/// Bound concurrent 256-socket hard-symmetric arrays below a typical 1024 FD
/// soft limit; excess attempts wait for a slot.
static HARD_SYMMETRIC_ARRAY_SLOTS: Semaphore = Semaphore::const_new(2);

impl std::fmt::Debug for PunchedSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PunchedSocket")
            .field("remote", &self.remote)
            .finish_non_exhaustive()
    }
}

fn window_step(window: PortWindow, incremental: bool) -> Option<u32> {
    let divisor = if incremental { 25 } else { 24 };
    let span = (window.count as u32).checked_sub(1)?;
    span.is_multiple_of(divisor).then_some(span / divisor)
}

/// The 25 punch-phase mappings in send order. The first two socket
/// allocations were consumed by the STUN probes, so the punch phase for
/// socket 0 starts at `window.base` (increasing) or at the window's high end
/// (decreasing).
fn peer_ports(window: PortWindow, incremental: bool) -> Option<Vec<u16>> {
    if window.is_none() {
        return None;
    }
    let step = window_step(window, incremental)?;
    if step == 0 {
        return None;
    }
    let mut ports = Vec::with_capacity(25);
    for index in 0..25u32 {
        let offset = if incremental { index } else { 24 - index };
        let port = window.base as u32 + offset * step;
        if port == 0 || port > u16::MAX as u32 {
            return None;
        }
        ports.push(port as u16);
    }
    Some(ports)
}

fn sample_ports(base: u16, count: u16) -> Vec<u16> {
    if count as usize <= MAX_PUNCH_TARGETS {
        return (0..count)
            .map(|offset| base.saturating_add(offset))
            .collect();
    }

    let mut ports = Vec::with_capacity(MAX_PUNCH_TARGETS);
    let mut push = |port: u16| {
        if ports.len() < MAX_PUNCH_TARGETS && !ports.contains(&port) {
            ports.push(port);
        }
    };
    push(base);
    // Socket arrays hold 25 sockets, so a window count encodes the allocation
    // step: 25*step+1 for increasing ports, 24*step+1 for decreasing ones.
    // Aim directly at the 23 advertised mappings instead of sampling blindly.
    let count = count as u32;
    for divisor in [25u32, 24u32] {
        if (count - 1).is_multiple_of(divisor) {
            let step = (count - 1) / divisor;
            for index in 0..23u32 {
                push((base as u32 + index * step).min(u16::MAX as u32) as u16);
            }
        }
    }
    for index in 0..MAX_PUNCH_TARGETS as u32 {
        let offset = index * (count - 1) / (MAX_PUNCH_TARGETS as u32 - 1);
        push((base as u32 + offset).min(u16::MAX as u32) as u16);
    }
    ports
}

/// Both peers have stable public mappings.
pub async fn punch_cone_to_cone(
    socket: UdpSocket,
    peer: SocketAddr,
    transaction: u32,
    limit: Duration,
) -> Result<PunchedSocket> {
    let packet = make_punch_packet(transaction);
    let deadline = Instant::now() + limit;
    let mut buffer = [0u8; 256];

    loop {
        if Instant::now() >= deadline {
            return Err(Error::Timeout("cone-to-cone punch"));
        }
        let _ = socket.send_to(&packet, peer).await;
        match timeout(PUNCH_SEND_INTERVAL, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, from)))
                if parse_punch_packet(&buffer[..length]) == Some(transaction)
                    && from.ip() == peer.ip() =>
            {
                // A peer may have signaled a different endpoint than the socket
                // it actually punches from. Confirm to the observed source so
                // both sides open the same mapping.
                confirm(&socket, &packet, from).await;
                return Ok(PunchedSocket {
                    socket,
                    remote: from,
                });
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) if retryable_recv_error(error.kind()) => {
                sleep(PUNCH_SEND_INTERVAL).await;
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {}
        }
    }
}

/// The initiator is symmetric and sprays from its socket array; the peer has
/// a stable mapping. `array` is the pre-signaled easy-symmetric array or
/// `None` for a hard-symmetric NAT, in which case the full birthday array is
/// created here.
pub async fn punch_sym_to_cone(
    array: Option<SocketArray>,
    peer: SocketAddr,
    transaction: u32,
    limit: Duration,
    listen_index: Option<usize>,
) -> Result<PunchedSocket> {
    punch_sym_to_cone_with_budget(
        array,
        peer,
        transaction,
        limit,
        listen_index,
        MAX_PUNCH_DATAGRAMS,
    )
    .await
}

pub async fn punch_sym_to_cone_with_budget(
    array: Option<SocketArray>,
    peer: SocketAddr,
    transaction: u32,
    limit: Duration,
    listen_index: Option<usize>,
    budget: usize,
) -> Result<PunchedSocket> {
    let pulse_interval = if array.is_some() {
        PUNCH_SEND_INTERVAL
    } else {
        PUNCH_PULSE_INTERVAL
    };
    let started = Instant::now();
    let _array_permit = if array.is_none() {
        Some(
            timeout_at(started + limit, HARD_SYMMETRIC_ARRAY_SLOTS.acquire())
                .await
                .map_err(|_| Error::Timeout("hard-symmetric socket slot"))?
                .map_err(|_| Error::Invalid("hard-symmetric socket limiter closed"))?,
        )
    } else {
        None
    };
    let remaining = limit.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(Error::Timeout("hard-symmetric socket slot"));
    }
    let array = match array {
        Some(array) => array,
        None => SocketArray::bind(SYM_TO_CONE_SOCKETS).await?,
    };
    punch_from_array(
        array,
        vec![peer],
        peer.ip(),
        transaction,
        remaining,
        None,
        listen_index,
        budget,
        pulse_interval,
    )
    .await
}

/// Both sides are easy symmetric: each aims at the other's advertised window.
pub async fn punch_both_easy(
    array: SocketArray,
    peer_ip: Ipv4Addr,
    peer_port: u16,
    peer_incremental: bool,
    window: PortWindow,
    transaction: u32,
    limit: Duration,
) -> Result<PunchedSocket> {
    punch_both_easy_with_budget(
        array,
        peer_ip,
        peer_port,
        peer_incremental,
        window,
        transaction,
        limit,
        None,
        MAX_PUNCH_DATAGRAMS,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn punch_both_easy_with_budget(
    array: SocketArray,
    peer_ip: Ipv4Addr,
    peer_port: u16,
    peer_incremental: bool,
    window: PortWindow,
    transaction: u32,
    limit: Duration,
    listen_index: Option<usize>,
    budget: usize,
) -> Result<PunchedSocket> {
    let ports = if window.is_none() {
        let predicted = if peer_incremental {
            peer_port as i32 + EASY_PORT_OFFSET
        } else {
            peer_port as i32 - EASY_PORT_OFFSET
        };
        vec![predicted.clamp(1, 65_535) as u16]
    } else {
        peer_ports(window, peer_incremental)
            .unwrap_or_else(|| sample_ports(window.base, window.count))
    };
    let rendezvous = ports[0];
    let targets = ports
        .into_iter()
        .map(|port| SocketAddr::new(IpAddr::V4(peer_ip), port))
        .collect();
    let agreed = (!window.is_none()).then(|| SocketAddr::new(IpAddr::V4(peer_ip), rendezvous));
    punch_from_array(
        array,
        targets,
        IpAddr::V4(peer_ip),
        transaction,
        limit,
        agreed,
        listen_index,
        budget,
        PUNCH_SEND_INTERVAL,
    )
    .await
}

/// The peer is symmetric and we have a stable mapping: aim at its window when
/// known, otherwise probe random ports across the full range (birthday attack).
/// Target validation, per-peer and per-target rate limits, and the send budget
/// bound the scan; it is best-effort because a hit depends on the random
/// probes matching the peer's current mapped ports.
pub async fn punch_cone_to_sym(
    socket: UdpSocket,
    peer: SocketAddr,
    window: PortWindow,
    peer_incremental: bool,
    transaction: u32,
    limit: Duration,
) -> Result<PunchedSocket> {
    punch_cone_to_sym_with_budget(
        socket,
        peer,
        window,
        peer_incremental,
        transaction,
        limit,
        MAX_PUNCH_DATAGRAMS,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn punch_cone_to_sym_with_budget(
    socket: UdpSocket,
    peer: SocketAddr,
    window: PortWindow,
    peer_incremental: bool,
    transaction: u32,
    limit: Duration,
    budget: usize,
) -> Result<PunchedSocket> {
    let peer_ip = peer.ip();
    if window.is_none() {
        return punch_cone_to_hard_symmetric(socket, peer_ip, transaction, limit, budget).await;
    }
    let ports = peer_ports(window, peer_incremental)
        .unwrap_or_else(|| sample_ports(window.base, window.count));
    let Some(rendezvous) = ports.first().copied() else {
        return Err(Error::Timeout("cone-to-symmetric punch"));
    };
    let mut index = 0usize;
    probe_single_socket(
        socket,
        peer_ip,
        transaction,
        limit,
        budget
            .min(MAX_PUNCH_DATAGRAMS)
            .min(ports.len().saturating_mul(WINDOW_SWEEPS)),
        PROBE_INTERVAL,
        || {
            let port = ports[index];
            index = (index + 1) % ports.len();
            port
        },
        |_| SocketAddr::new(peer_ip, rendezvous),
    )
    .await
}

/// Birthday-style probe of a hard-symmetric peer: the peer's array opens
/// `SYM_TO_CONE_SOCKETS` mappings, while this side sends distinct random target
/// ports at a bounded rate. The 256-socket / 2048-probe point yields
/// `1 - exp(-256 * 2048 / 65535) = 99.97%` over a 65535-port space; the direct
/// 4096-probe budget reaches 99.99999%. Mappings are assumed to live through
/// the sweep (the symmetric side pulses them every second).
async fn punch_cone_to_hard_symmetric(
    socket: UdpSocket,
    peer_ip: IpAddr,
    transaction: u32,
    limit: Duration,
    budget: usize,
) -> Result<PunchedSocket> {
    use rand::seq::SliceRandom;
    let mut ports: Vec<u16> = (1..=u16::MAX).collect();
    ports.shuffle(&mut rand::rng());
    let probe_count = budget.min(BIRTHDAY_MAX_PROBES).min(ports.len());
    let mut index = 0usize;
    probe_single_socket(
        socket,
        peer_ip,
        transaction,
        limit,
        probe_count,
        PROBE_INTERVAL,
        || {
            let port = ports[index];
            index = (index + 1) % ports.len();
            port
        },
        |from| from,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn probe_single_socket<N, R>(
    socket: UdpSocket,
    peer_ip: IpAddr,
    transaction: u32,
    limit: Duration,
    probe_count: usize,
    probe_interval: Duration,
    mut next_port: N,
    remote_for: R,
) -> Result<PunchedSocket>
where
    N: FnMut() -> u16,
    R: Fn(SocketAddr) -> SocketAddr,
{
    let packet = make_punch_packet(transaction);
    let deadline = Instant::now() + limit;
    let mut buffer = [0u8; 256];
    let mut sent = 0usize;
    let mut next_send = Instant::now();

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if sent < probe_count && now >= next_send {
            let target = SocketAddr::new(peer_ip, next_port());
            match socket.send_to(&packet, target).await {
                Ok(_) => {
                    sent += 1;
                    next_send = now + probe_interval;
                }
                Err(error) if retryable_recv_error(error.kind()) => {
                    tracing::debug!(%target, %error, "punch probe send failed");
                    next_send = now + probe_interval;
                }
                Err(error) => return Err(error.into()),
            }
            continue;
        }
        let listen_until = if sent < probe_count {
            next_send.min(deadline)
        } else {
            deadline
        };
        let remaining = listen_until.saturating_duration_since(now);
        if remaining.is_zero() {
            continue;
        }
        match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, from)))
                if parse_punch_packet(&buffer[..length]) == Some(transaction)
                    && from.ip() == peer_ip =>
            {
                let remote = remote_for(from);
                confirm(&socket, &packet, remote).await;
                return Ok(PunchedSocket { socket, remote });
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) if retryable_recv_error(error.kind()) => {
                sleep(Duration::from_millis(1)).await;
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {}
        }
    }

    Err(Error::Timeout("cone-to-symmetric punch"))
}

fn retryable_recv_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    )
}

#[allow(clippy::too_many_arguments)]
async fn punch_from_array(
    array: SocketArray,
    mut targets: Vec<SocketAddr>,
    expected_ip: IpAddr,
    transaction: u32,
    limit: Duration,
    agreed_remote: Option<SocketAddr>,
    listen_index: Option<usize>,
    budget: usize,
    pulse_interval: Duration,
) -> Result<PunchedSocket> {
    if targets.is_empty() {
        return Err(Error::Invalid("the punch target set is empty"));
    }
    targets.truncate(MAX_PUNCH_TARGETS);
    let packet = make_punch_packet(transaction);
    let deadline = Instant::now() + limit;
    let mut budget = budget.min(MAX_PUNCH_DATAGRAMS);
    let mut cursor = 0usize;

    if let Some(index) = listen_index {
        let sockets = array.sockets().len();
        if index >= sockets {
            return Err(Error::Invalid("the agreed socket index is out of range"));
        }
        let mut buffer = [0u8; 256];
        while Instant::now() < deadline {
            send_array_round(&array, &packet, &targets, &mut budget, &mut cursor).await?;
            let round_end = (Instant::now() + PUNCH_SEND_INTERVAL).min(deadline);
            loop {
                let remaining = round_end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match timeout_at(round_end, array.sockets()[index].recv_from(&mut buffer)).await {
                    Ok(Ok((length, from)))
                        if parse_punch_packet(&buffer[..length]) == Some(transaction)
                            && from.ip() == expected_ip =>
                    {
                        let remote = agreed_remote.unwrap_or(from);
                        confirm(&array.sockets()[index], &packet, remote).await;
                        let socket = array
                            .into_sockets()
                            .into_iter()
                            .nth(index)
                            .ok_or(Error::Invalid("the agreed socket disappeared"))?;
                        return Ok(PunchedSocket { socket, remote });
                    }
                    Ok(Ok(_)) => continue,
                    Ok(Err(error)) if retryable_recv_error(error.kind()) => {
                        sleep(Duration::from_millis(1)).await;
                    }
                    Ok(Err(error)) => return Err(error.into()),
                    Err(_) => break,
                }
            }
        }
        return Err(Error::Timeout("socket-array punch"));
    }

    let mut listeners = FuturesUnordered::new();
    for (index, socket) in array.sockets().iter().enumerate() {
        listeners.push(async move {
            let mut buffer = [0u8; 256];
            loop {
                match socket.recv_from(&mut buffer).await {
                    Ok((length, from))
                        if from.ip() == expected_ip
                            && parse_punch_packet(&buffer[..length]) == Some(transaction) =>
                    {
                        return Ok((index, from));
                    }
                    Ok(_) => {}
                    Err(error) if retryable_recv_error(error.kind()) => {
                        sleep(Duration::from_millis(1)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        });
    }

    send_array_round(&array, &packet, &targets, &mut budget, &mut cursor).await?;

    let found: Option<(usize, SocketAddr)> = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break None;
        }
        tokio::select! {
            result = listeners.next() => {
                match result {
                    Some(Ok(value)) => break Some(value),
                    Some(Err(error)) => return Err(error.into()),
                    None => break None,
                }
            }
            sent = pulse_send(
                pulse_interval,
                &array,
                &packet,
                &targets,
                &mut budget,
                &mut cursor,
            ) => {
                sent?;
            }
        }
    };
    drop(listeners);

    let Some((index, source)) = found else {
        return Err(Error::Timeout("socket-array punch"));
    };
    // With an advertised window both sides agree to use the first mapping in
    // that window. The peer listens on that socket, which is not necessarily
    // the source port of the first packet we received.
    let remote = agreed_remote.unwrap_or(source);
    if let Some(socket) = array.sockets().get(index) {
        confirm(socket, &packet, remote).await;
    }
    let socket = array
        .into_sockets()
        .into_iter()
        .nth(index)
        .ok_or(Error::Invalid("the winning socket disappeared"))?;
    Ok(PunchedSocket { socket, remote })
}

async fn send_array_round(
    array: &SocketArray,
    packet: &[u8],
    targets: &[SocketAddr],
    budget: &mut usize,
    cursor: &mut usize,
) -> Result<()> {
    let sockets = array.sockets();
    if sockets.is_empty() || targets.is_empty() {
        return Ok(());
    }
    let total = targets.len() * sockets.len();
    let mut attempts = 0usize;
    while *budget > 0 && attempts < total {
        let index = *cursor % total;
        *cursor = (index + 1) % total;
        let target = targets[index / sockets.len()];
        let socket = &sockets[index % sockets.len()];
        attempts += 1;
        match socket.send_to(packet, target).await {
            Ok(_) => *budget -= 1,
            Err(error) if retryable_recv_error(error.kind()) => {
                tracing::debug!(%target, %error, "punch send failed");
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn pulse_send(
    interval: Duration,
    array: &SocketArray,
    packet: &[u8],
    targets: &[SocketAddr],
    budget: &mut usize,
    cursor: &mut usize,
) -> Result<()> {
    sleep(interval).await;
    send_array_round(array, packet, targets, budget, cursor).await
}

async fn confirm(socket: &UdpSocket, packet: &[u8; 64], remote: SocketAddr) {
    let end = Instant::now() + CONFIRM_DURATION;
    while Instant::now() < end {
        let _ = socket.send_to(packet, remote).await;
        sleep(CONFIRM_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_geometry_yields_the_25_punch_mappings() {
        let increasing = PortWindow {
            base: 10_000,
            count: 25 * 4 + 1,
        };
        let ports = peer_ports(increasing, true).unwrap();
        assert_eq!(ports.len(), 25);
        assert_eq!(ports[0], 10_000);
        assert_eq!(ports[24], 10_096);

        let decreasing = PortWindow {
            base: 20_000,
            count: 24 * 4 + 1,
        };
        let ports = peer_ports(decreasing, false).unwrap();
        assert_eq!(ports.len(), 25);
        assert_eq!(ports[0], 20_096);
        assert_eq!(ports[24], 20_000);

        assert!(peer_ports(PortWindow { base: 0, count: 25 }, true).is_none());
    }

    #[test]
    fn a_large_window_is_sampled_across_its_whole_range() {
        let ports = sample_ports(10_000, 256);
        assert_eq!(ports.len(), MAX_PUNCH_TARGETS);
        assert_eq!(ports.first(), Some(&10_000));
        assert_eq!(ports.last(), Some(&10_255));
        assert_eq!(
            sample_ports(10_000, 8),
            (10_000..10_008).collect::<Vec<_>>()
        );
    }

    async fn bound() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        (socket, address)
    }

    #[tokio::test]
    async fn cone_to_cone_succeeds_from_both_sides() {
        let (a, a_addr) = bound().await;
        let (b, b_addr) = bound().await;
        let transaction = 7;
        let a_task = punch_cone_to_cone(a, b_addr, transaction, Duration::from_secs(3));
        let b_task = punch_cone_to_cone(b, a_addr, transaction, Duration::from_secs(3));
        let (a, b) = tokio::join!(a_task, b_task);
        assert_eq!(a.unwrap().remote, b_addr);
        assert_eq!(b.unwrap().remote, a_addr);
    }

    #[tokio::test]
    async fn an_array_hits_the_peer_from_one_of_its_sockets() {
        let (peer, peer_addr) = bound().await;
        let array = SocketArray::bind(4).await.unwrap();
        let first_port = array.sockets()[0].local_addr().unwrap().port();
        let first = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), first_port);
        let transaction = 11;

        let array_task = punch_sym_to_cone(
            Some(array),
            peer_addr,
            transaction,
            Duration::from_secs(3),
            None,
        );
        let peer_task = punch_cone_to_cone(peer, first, transaction, Duration::from_secs(3));
        let (array_socket, peer_socket) = tokio::join!(array_task, peer_task);
        assert_eq!(array_socket.unwrap().remote, peer_addr);
        assert_eq!(
            peer_socket.unwrap().remote.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
    }

    #[tokio::test]
    async fn easy_symmetric_arrays_agree_on_the_advertised_socket() {
        let a = SocketArray::bind(4).await.unwrap();
        let b = SocketArray::bind(4).await.unwrap();
        let a_base = a.sockets()[0].local_addr().unwrap().port();
        let b_base = b.sockets()[0].local_addr().unwrap().port();
        let transaction = 19;

        let a_task = punch_both_easy_with_budget(
            a,
            Ipv4Addr::LOCALHOST,
            b_base,
            true,
            PortWindow {
                base: b_base,
                count: 4,
            },
            transaction,
            Duration::from_secs(3),
            Some(0),
            MAX_PUNCH_DATAGRAMS,
        );
        let b_task = punch_both_easy_with_budget(
            b,
            Ipv4Addr::LOCALHOST,
            a_base,
            false,
            PortWindow {
                base: a_base,
                count: 4,
            },
            transaction,
            Duration::from_secs(3),
            Some(0),
            MAX_PUNCH_DATAGRAMS,
        );
        let (a, b) = tokio::join!(a_task, b_task);
        let a = a.unwrap();
        let b = b.unwrap();
        assert_eq!(a.remote.port(), b_base);
        assert_eq!(b.remote.port(), a_base);
        assert_eq!(a.socket.local_addr().unwrap().port(), a_base);
        assert_eq!(b.socket.local_addr().unwrap().port(), b_base);
    }

    #[tokio::test]
    async fn easy_symmetric_geometry_binds_the_rendezvous_socket() {
        let a = SocketArray::bind(25).await.unwrap();
        let b = SocketArray::bind(25).await.unwrap();
        // Punch-phase mappings start at socket 0 after the two STUN probes.
        let a_inc = a.sockets()[0].local_addr().unwrap().port();
        let b_dec = b.sockets()[0].local_addr().unwrap().port();
        let transaction = 23;

        let a_task = punch_both_easy_with_budget(
            a,
            Ipv4Addr::LOCALHOST,
            b_dec,
            false,
            PortWindow {
                base: b_dec - 24,
                count: 25,
            },
            transaction,
            Duration::from_secs(3),
            Some(0),
            MAX_PUNCH_DATAGRAMS,
        );
        let b_task = punch_both_easy_with_budget(
            b,
            Ipv4Addr::LOCALHOST,
            a_inc,
            true,
            PortWindow {
                base: a_inc,
                count: 26,
            },
            transaction,
            Duration::from_secs(3),
            Some(0),
            MAX_PUNCH_DATAGRAMS,
        );
        let (a, b) = tokio::join!(a_task, b_task);
        let a = a.unwrap();
        let b = b.unwrap();
        assert_eq!(a.socket.local_addr().unwrap().port(), a_inc);
        assert_eq!(b.socket.local_addr().unwrap().port(), b_dec);
        assert_eq!(a.remote.port(), b_dec);
        assert_eq!(b.remote.port(), a_inc);
    }

    #[tokio::test]
    async fn a_cone_aims_at_a_symmetric_window() {
        let (server, server_addr) = bound().await;
        let (client, client_addr) = bound().await;
        let transaction = 13;
        let window = PortWindow {
            base: client_addr.port(),
            count: 1,
        };

        let server_task = punch_cone_to_sym(
            server,
            client_addr,
            window,
            true,
            transaction,
            Duration::from_secs(3),
        );
        let client_task =
            punch_cone_to_cone(client, server_addr, transaction, Duration::from_secs(3));

        let (server, client) = tokio::join!(server_task, client_task);
        assert_eq!(server.unwrap().remote, client_addr);
        assert_eq!(client.unwrap().remote, server_addr);
    }

    #[tokio::test]
    async fn birthday_probe_hits_a_known_port() {
        let (prober, _prober_addr) = bound().await;
        let (target, target_addr) = bound().await;
        let transaction = 29;
        let target_task = async {
            let mut buffer = [0u8; 256];
            let (length, from) = target.recv_from(&mut buffer).await.unwrap();
            assert_eq!(parse_punch_packet(&buffer[..length]), Some(transaction));
            target
                .send_to(&make_punch_packet(transaction), from)
                .await
                .unwrap();
            target
        };
        let probe_task = probe_single_socket(
            prober,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            transaction,
            Duration::from_secs(4),
            1,
            PROBE_INTERVAL,
            || target_addr.port(),
            |from| from,
        );
        let (result, _target) = tokio::join!(probe_task, target_task);
        assert_eq!(result.unwrap().remote, target_addr);
    }

    #[tokio::test]
    async fn zero_budget_probe_still_listens() {
        let (prober, prober_addr) = bound().await;
        let (target, target_addr) = bound().await;
        let transaction = 31;
        let target_task = async {
            sleep(Duration::from_millis(20)).await;
            target
                .send_to(&make_punch_packet(transaction), prober_addr)
                .await
                .unwrap();
            target
        };
        let probe_task = probe_single_socket(
            prober,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            transaction,
            Duration::from_secs(2),
            0,
            PROBE_INTERVAL,
            || 0,
            |from| from,
        );
        let (result, _target) = tokio::join!(probe_task, target_task);
        assert_eq!(result.unwrap().remote, target_addr);
    }

    #[tokio::test]
    async fn a_windowless_cone_waits_for_the_symmetric_peer() {
        let (server, server_addr) = bound().await;
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
        let transaction = 17;

        let array = SocketArray::bind(4).await.unwrap();
        let server_task = punch_cone_to_sym(
            server,
            peer,
            PortWindow::NONE,
            false,
            transaction,
            Duration::from_secs(3),
        );
        let client_task = punch_sym_to_cone(
            Some(array),
            server_addr,
            transaction,
            Duration::from_secs(3),
            None,
        );
        let (server, client) = tokio::join!(server_task, client_task);

        assert_eq!(server.unwrap().remote.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(client.unwrap().remote, server_addr);
    }
}
