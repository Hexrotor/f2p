//! The `/libp2p/autonat/2/dial-request` handler.
//!
//! The rate limiter is a sliding one-minute window with four limits: global
//! 60, per peer 12, dial-data 12, and at most 2 concurrent requests per peer.
//! Requests that need dial data are answered only after the client has
//! uploaded 30 000–100 000 bytes, followed by a random wait of up to three
//! seconds against thundering herds.

mod rate_limiter;

use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) use rate_limiter::RateLimiter;
use rate_limiter::{AMPLIFICATION_ATTACK_PREVENTION_DIAL_WAIT, CompleteOnDrop};

use libp2p::{Multiaddr, PeerId, multiaddr::Protocol};

use crate::{
    InboundStream,
    autonat_v2::{
        DIAL_BACK_DIAL_TIMEOUT, MAX_HANDSHAKE_SIZE_BYTES, MAX_PEER_ADDRESSES,
        MIN_HANDSHAKE_SIZE_BYTES, STREAM_TIMEOUT,
        dialer::{DialBackRequest, DialBackStatus},
        proto::{
            self, DialDataRequest, DialResponse, DialStatus, MAX_MSG_SIZE, Message, ResponseStatus,
        },
    },
};

/// The handler state minus metrics and test hooks: the rate limiter and the
/// dialer channel.
pub(crate) struct Server {
    pub(crate) limiter: Arc<Mutex<RateLimiter>>,
    pub(crate) dialer: tokio::sync::mpsc::Sender<DialBackRequest>,
    pub(crate) allow_private_addrs: bool,
}

impl Server {
    pub(crate) fn new(dialer: tokio::sync::mpsc::Sender<DialBackRequest>) -> Self {
        Self {
            limiter: Arc::new(Mutex::new(RateLimiter::new())),
            dialer,
            allow_private_addrs: false,
        }
    }

    /// Serve every inbound `/libp2p/autonat/2/dial-request` in its own task.
    pub(crate) fn spawn(self: std::sync::Arc<Self>, mut inbound: crate::InboundStreams) {
        tokio::spawn(async move {
            while let Some(s) = inbound.next().await {
                let server = self.clone();
                tokio::spawn(async move { server.serve(s).await });
            }
        });
    }

    /// Close: unregister the handler, close the throwaway dialer host, then
    /// close the limiter. Handler teardown belongs to the actor's exit and the
    /// dialer to the shutdown channel, so only the limiter half is here.
    pub(crate) fn close(&self) {
        self.limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close();
    }

    /// Handle one dial request: rate-limit, parse, optionally request dial
    /// data, dial back, and answer.
    pub(crate) async fn serve(&self, s: InboundStream) {
        let p = s.peer;
        let mut stream = s.stream;
        // The stream deadline is set **before** the rate-limit check, so it
        // bounds every read and every write on the stream, including the
        // rejection responses. Each write below is run against this instant; a
        // peer that never reads cannot pin a task.
        let deadline = tokio::time::Instant::now() + STREAM_TIMEOUT;
        // Check the rate limit before parsing the request: a rejected peer's
        // message is never decoded.
        let accepted = self
            .limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept(p, Instant::now());
        if !accepted {
            let msg = Message {
                msg: Some(proto::message::Msg::DialResponse(DialResponse {
                    status: ResponseStatus::ERequestRejected as i32,
                    ..DialResponse::default()
                })),
            };
            if write_by(deadline, &mut stream, &msg).await {
                close_by(deadline, &mut stream).await;
            } else {
                crate::Stream::reset(stream);
            }
            return;
        }
        // Complete the request on every exit path.
        let _complete = CompleteOnDrop {
            limiter: self.limiter.clone(),
            peer: p,
        };

        let msg: Message =
            match tokio::time::timeout_at(deadline, proto::read_msg(&mut stream, MAX_MSG_SIZE))
                .await
            {
                Ok(Ok(m)) => m,
                _ => {
                    crate::Stream::reset(stream);
                    return;
                }
            };
        let Some(proto::message::Msg::DialRequest(req)) = &msg.msg else {
            crate::Stream::reset(stream);
            return;
        };

        // Parse the peer's addresses: the first public, dialable one is used.
        let mut dial_addr: Option<Multiaddr> = None;
        let mut addr_idx = 0usize;
        for (i, ab) in req.addrs.iter().enumerate() {
            if i >= MAX_PEER_ADDRESSES {
                break;
            }
            let Ok(a) = Multiaddr::try_from(ab.clone()) else {
                continue;
            };
            if !self.allow_private_addrs && !libp2p::autonat::v1::service::is_public_addr(&a) {
                continue;
            }
            if !can_dial(&a) {
                continue;
            }
            dial_addr = Some(a);
            addr_idx = i;
            break;
        }
        let Some(dial_addr) = dial_addr else {
            let msg = Message {
                msg: Some(proto::message::Msg::DialResponse(DialResponse {
                    status: ResponseStatus::EDialRefused as i32,
                    ..DialResponse::default()
                })),
            };
            if write_by(deadline, &mut stream, &msg).await {
                close_by(deadline, &mut stream).await;
            } else {
                crate::Stream::reset(stream);
            }
            return;
        };
        let nonce = req.nonce;

        // The default dial-data policy is amplification attack prevention.
        let need_dial_data = amplification_attack_prevention(&s.observed_addr, &dial_addr);
        if need_dial_data
            && !self
                .limiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .accept_dial_data_request(Instant::now())
        {
            let msg = Message {
                msg: Some(proto::message::Msg::DialResponse(DialResponse {
                    status: ResponseStatus::ERequestRejected as i32,
                    ..DialResponse::default()
                })),
            };
            if write_by(deadline, &mut stream, &msg).await {
                close_by(deadline, &mut stream).await;
            } else {
                crate::Stream::reset(stream);
            }
            return;
        }
        if need_dial_data {
            let num_bytes = min_handshake_size() + rand::random_range(0..max_handshake_delta());
            if get_dial_data(&mut stream, addr_idx, num_bytes, deadline)
                .await
                .is_err()
            {
                crate::Stream::reset(stream);
                return;
            }
            // Wait for a random interval to prevent thundering-herd style
            // attacks on a victim. The wait is drawn on a nanosecond
            // duration, so it is a random number of nanoseconds in `[0, 3s]`.
            let wait_nanos = rand::random_range(
                0..(AMPLIFICATION_ATTACK_PREVENTION_DIAL_WAIT.as_nanos() as u64 + 1),
            );
            if tokio::time::timeout_at(
                deadline,
                tokio::time::sleep(Duration::from_nanos(wait_nanos)),
            )
            .await
            .is_err()
            {
                crate::Stream::reset(stream);
                return;
            }
        }

        let dial_status = self.dial_back(p, dial_addr, nonce, deadline).await;
        let msg = Message {
            msg: Some(proto::message::Msg::DialResponse(DialResponse {
                status: ResponseStatus::Ok as i32,
                addr_idx: addr_idx as u32,
                dial_status: dial_status as i32,
            })),
        };
        if !write_by(deadline, &mut stream, &msg).await {
            crate::Stream::reset(stream);
            return;
        }
        close_by(deadline, &mut stream).await;
    }

    /// Dial over the throwaway swarm and map the outcome to a `DialStatus`.
    async fn dial_back(
        &self,
        p: PeerId,
        addr: Multiaddr,
        nonce: u64,
        stream_deadline: tokio::time::Instant,
    ) -> i32 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let req = DialBackRequest {
            peer: p,
            addr,
            nonce,
            reply: tx,
        };
        // The outer context already carries the stream deadline, so the
        // effective budget is the smaller of the two.
        let dial_deadline =
            (tokio::time::Instant::now() + DIAL_BACK_DIAL_TIMEOUT).min(stream_deadline);
        if self.dialer.send(req).await.is_err() {
            return DialStatus::EDialError as i32;
        }
        match tokio::time::timeout_at(dial_deadline, rx).await {
            Ok(Ok(DialBackStatus::Ok)) => DialStatus::Ok as i32,
            Ok(Ok(DialBackStatus::DialBackErr)) => DialStatus::EDialBackError as i32,
            _ => DialStatus::EDialError as i32,
        }
    }
}

fn min_handshake_size() -> usize {
    MIN_HANDSHAKE_SIZE_BYTES
}

/// One framed write bounded by the stream's absolute deadline. Returns
/// whether the write completed in time; on `false` the caller resets the
/// stream.
async fn write_by(
    deadline: tokio::time::Instant,
    stream: &mut crate::Stream,
    msg: &Message,
) -> bool {
    matches!(
        tokio::time::timeout_at(deadline, proto::write_msg(stream, msg)).await,
        Ok(Ok(()))
    )
}

/// Close the stream bounded by the deadline. The close runs regardless of
/// the deadline, so a timeout here is not reported; the stream is still
/// dropped (which resets it).
async fn close_by(deadline: tokio::time::Instant, stream: &mut crate::Stream) {
    let _ = tokio::time::timeout_at(deadline, stream.close()).await;
}

fn max_handshake_delta() -> usize {
    MAX_HANDSHAKE_SIZE_BYTES - MIN_HANDSHAKE_SIZE_BYTES
}

/// Send the size request, then read exactly that many payload bytes.
async fn get_dial_data(
    stream: &mut crate::Stream,
    addr_idx: usize,
    num_bytes: usize,
    deadline: tokio::time::Instant,
) -> Result<(), ()> {
    let msg = Message {
        msg: Some(proto::message::Msg::DialDataRequest(DialDataRequest {
            addr_idx: addr_idx as u32,
            num_bytes: num_bytes as u64,
        })),
    };
    if !write_by(deadline, stream, &msg).await {
        return Err(());
    }
    read_dial_data(num_bytes, stream, deadline).await
}

/// Read the dial-data payload, including its byte-counting arithmetic:
///
/// The protobuf body is `(oneof tag+len)(data field tag+len varint)(payload)`,
/// so the payload is the frame length minus the two headers, each of which is
/// one byte longer when its length exceeds 127. The minimum-size check exists
/// so a peer cannot force a lot of compute by sending many tiny messages.
async fn read_dial_data(
    num_bytes: usize,
    stream: &mut crate::Stream,
    deadline: tokio::time::Instant,
) -> Result<(), ()> {
    let mut remain = num_bytes as i64;
    while remain > 0 {
        let raw = match tokio::time::timeout_at(deadline, proto::read_raw_msg(stream, MAX_MSG_SIZE))
            .await
        {
            Ok(Ok(r)) => r,
            _ => return Err(()),
        };
        let mut bytes_len = raw.len() as i64;
        bytes_len -= 2;
        if bytes_len > 127 {
            bytes_len -= 1;
        }
        bytes_len -= 2;
        if bytes_len > 127 {
            bytes_len -= 1;
        }
        if bytes_len > 0 {
            remain -= bytes_len;
        }
        if bytes_len < 100 && remain > 0 {
            return Err(());
        }
    }
    Ok(())
}

/// Request dial data whenever the observed and dialled IPs differ, or either
/// is not an IP.
fn amplification_attack_prevention(observed: &Multiaddr, dial: &Multiaddr) -> bool {
    let Some(observed_ip) = to_ip(observed) else {
        return true;
    };
    let Some(dial_ip) = to_ip(dial) else {
        return true;
    };
    observed_ip != dial_ip
}

/// Extract the IP, shared with the resource manager's per-IP charging.
fn to_ip(addr: &Multiaddr) -> Option<IpAddr> {
    crate::multiaddr_ext::to_ip(addr)
}

/// Whether the dial-back swarm can dial this address: addresses without a
/// dial-capable transport, unspecified addresses, and IPv6 link-local ones
/// are rejected.
///
/// The transport set is the **dial-back** swarm's, not the main host's: the
/// dialer copies the main host's transports but not its relay, so it never
/// installs the circuit transport and a `/p2p-circuit` address is refused.
/// The same holds here: [`super::dialer`] builds TCP/QUIC/DNS only. The gater
/// and black-hole checks are not configured anywhere in this crate, and the
/// self-address check is moot: only public addresses reach this call.
fn can_dial(addr: &Multiaddr) -> bool {
    let protos: Vec<Protocol<'_>> = addr.iter().collect();
    // A leading `/ip6zone` is stripped **only** when an `/ip6` follows it;
    // otherwise the address yields no first IP component and both predicates
    // are false.
    match crate::autonat_v2::addrs::zoneless_first(addr) {
        // Unspecified IP.
        Some(Protocol::Ip4(v4)) if v4.is_unspecified() => return false,
        Some(Protocol::Ip6(v6)) if v6.is_unspecified() => return false,
        // Link-local unicast **or** multicast, `fe80::/10` and `ff02::/16`.
        Some(Protocol::Ip6(v6)) if is_ip6_link_local(&v6) => return false,
        _ => {}
    }
    let mut has_transport = false;
    for p in &protos {
        match p {
            // TCP dials `{ip4,ip6,dns,dns4,dns6}/tcp` and QUIC only
            // `/ip{4,6}/udp/quic-v1`; draft-29 `/quic` is deliberately
            // excluded.
            Protocol::Tcp(_) | Protocol::QuicV1 => has_transport = true,
            // These protocols answer over the same QUIC socket when enabled,
            // but the dial-back swarm enables neither, so they are not
            // dialable.
            Protocol::WebTransport | Protocol::WebRTCDirect | Protocol::P2pWebRtcDirect => {
                return false;
            }
            // No websocket transport is configured.
            Protocol::Ws(_) | Protocol::Wss(_) => return false,
            // No circuit transport on the dial-back swarm.
            Protocol::P2pCircuit => return false,
            _ => {}
        }
    }
    has_transport
}

/// True for IPv6 link-local unicast (`fe80::/10`) or link-local multicast
/// (any `ff?2::` address, so `ff12::` counts and `ff05::` does not).
fn is_ip6_link_local(v6: &std::net::Ipv6Addr) -> bool {
    let seg = v6.segments()[0];
    (seg & 0xffc0) == 0xfe80 || (seg & 0xff0f) == 0xff02
}

#[cfg(test)]
mod tests;
