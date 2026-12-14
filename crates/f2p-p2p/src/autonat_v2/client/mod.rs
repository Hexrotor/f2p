//! The requesting side of AutoNATv2: asks a server to dial it back.

pub(crate) mod addrs;

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
};

use libp2p::{Multiaddr, PeerId};

use crate::autonat_v2::{
    DIAL_BACK_MAX_MSG_SIZE, DIAL_BACK_STREAM_TIMEOUT, DIAL_PROTOCOL, MAX_HANDSHAKE_SIZE_BYTES,
    MAX_MSG_SIZE, Reachability, ReachabilityResult, Request, STREAM_TIMEOUT,
    proto::{
        self, DialDataResponse, DialRequest as DialRequestMsg, DialResponse, DialStatus, Message,
        ResponseStatus,
    },
};

use addrs::are_addrs_consistent;

/// Nonce → the local multiaddr of the connection the dial-back arrived on.
/// Shared between the request that registers a nonce and the
/// `/libp2p/autonat/2/dial-back` handler that answers it.
///
/// The channel has capacity 1: a second dial-back for a live nonce hits the
/// non-blocking send's failure path and is answered with "multiple dialbacks
/// received", which is why the entry must stay in the map until the request
/// returns.
pub(crate) type DialBackQueues = Arc<Mutex<HashMap<u64, tokio::sync::mpsc::Sender<Multiaddr>>>>;

pub(crate) fn new_dial_back_queues() -> DialBackQueues {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Open the `/libp2p/autonat/2/dial-request` stream, then run the exchange.
pub(crate) async fn get_reachability(
    node: &crate::Node,
    p: PeerId,
    reqs: &[Request],
) -> Result<ReachabilityResult, String> {
    // One deadline bounds the open and the whole exchange.
    let deadline = tokio::time::Instant::now() + STREAM_TIMEOUT;
    let s = match tokio::time::timeout_at(
        deadline,
        node.new_stream_with(p, DIAL_PROTOCOL, crate::RelayPolicy::Direct, STREAM_TIMEOUT),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(format!("open {DIAL_PROTOCOL} stream failed: {e}")),
        Err(_) => return Err(format!("open {DIAL_PROTOCOL} stream failed: timeout")),
    };
    let queues = node.dial_back_queues();
    match tokio::time::timeout_at(deadline, run_request(s, queues, reqs, deadline)).await {
        Ok(r) => r,
        Err(_) => Err("dial request timed out".into()),
    }
}

/// Run the exchange once the `/libp2p/autonat/2/dial-request` stream is open.
///
/// The exchange normally ends in a close; the I/O and framing error paths
/// reset the stream instead. Reset is terminal, so those paths end in a reset
/// even though the close would still run; every other path — including the
/// ones that return an error about the *response* — ends in a close.
pub(crate) async fn run_request(
    mut s: crate::Stream,
    queues: DialBackQueues,
    reqs: &[Request],
    deadline: tokio::time::Instant,
) -> Result<ReachabilityResult, String> {
    let (res, reset) = run_request_inner(&mut s, queues, reqs, deadline).await;
    if reset {
        crate::Stream::reset(s);
    } else {
        let _ = tokio::time::timeout_at(deadline, s.close()).await;
    }
    res
}

/// The body of [`run_request`]. The flag is whether the exchange ends in
/// `s.Reset()`: `true` for every I/O or framing failure, `false` when the
/// stream carried a well-formed exchange whose *result* is an error.
async fn run_request_inner(
    s: &mut crate::Stream,
    queues: DialBackQueues,
    reqs: &[Request],
    deadline: tokio::time::Instant,
) -> (Result<ReachabilityResult, String>, bool) {
    let nonce: u64 = rand::random();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    queues
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(nonce, tx);
    // The queue is removed on every exit path.
    let guard = RemoveOnDrop {
        queues: queues.clone(),
        nonce,
    };

    let msg = new_dial_request(reqs, nonce);
    if let Err(e) = proto::write_msg(s, &msg).await {
        return (Err(format!("dial request write failed: {e}")), true);
    }

    let mut msg: Message = match proto::read_msg(s, MAX_MSG_SIZE).await {
        Ok(m) => m,
        Err(e) => return (Err(format!("dial msg read failed: {e}")), true),
    };

    match &msg.msg {
        Some(proto::message::Msg::DialResponse(_)) => {}
        Some(proto::message::Msg::DialDataRequest(req)) => {
            if let Err(e) = validate_dial_data_request(reqs, &msg) {
                drop(guard);
                return (Err(format!("invalid dial data request: {e}")), true);
            }
            let num_bytes = req.num_bytes as usize;
            if let Err(e) = send_dial_data(num_bytes, s, &mut msg).await {
                return (Err(format!("dial data send failed: {e}")), true);
            }
            msg = match proto::read_msg(s, MAX_MSG_SIZE).await {
                Ok(m) => m,
                Err(e) => return (Err(format!("dial response read failed: {e}")), true),
            };
            if !matches!(msg.msg, Some(proto::message::Msg::DialResponse(_))) {
                drop(guard);
                return (Err("invalid response type".into()), true);
            }
        }
        _ => {
            drop(guard);
            return (Err("invalid msg type".into()), true);
        }
    }

    let Some(proto::message::Msg::DialResponse(resp)) = msg.msg else {
        unreachable!("checked above")
    };
    if resp.response_status() != Some(ResponseStatus::Ok) {
        // E_DIAL_REFUSED influences the priority of future address
        // verification.
        if resp.response_status() == Some(ResponseStatus::EDialRefused) {
            drop(guard);
            return (
                Ok(ReachabilityResult {
                    addr: Multiaddr::empty(),
                    idx: 0,
                    reachability: Reachability::Unknown,
                    all_addrs_refused: true,
                }),
                false,
            );
        }
        drop(guard);
        return (
            Err(format!(
                "dial request failed: response status {} {}",
                resp.status,
                proto::response_status_name(resp.status)
            )),
            false,
        );
    }
    if resp.dial_status == DialStatus::Unused as i32 {
        drop(guard);
        return (
            Err("invalid response: invalid dial status UNUSED".into()),
            false,
        );
    }
    if resp.addr_idx as usize >= reqs.len() {
        drop(guard);
        return (
            Err(format!(
                "invalid response: addr index out of range: {} [0-{})",
                resp.addr_idx,
                reqs.len()
            )),
            false,
        );
    }
    // Wait for the nonce from the server.
    //
    // Three things can end the wait: the dial-back address arrives, the
    // request's outer 15 s deadline fires, or a `DIAL_BACK_STREAM_TIMEOUT`
    // timer fires. Both timeout paths leave `dial_back_addr` as `None` and
    // **fall through to `new_result`**, which then reports the
    // address-inconsistency error — they do not fail the exchange with a
    // timeout. Taking the earlier of the two deadlines reproduces that:
    // whichever fires, `dial_back_addr` stays `None`.
    let mut dial_back_addr = None;
    if resp.dial_status == DialStatus::Ok as i32
        && let Ok(Some(addr)) = tokio::time::timeout_at(
            deadline.min(tokio::time::Instant::now() + DIAL_BACK_STREAM_TIMEOUT),
            rx.recv(),
        )
        .await
    {
        dial_back_addr = Some(addr);
    }
    drop(guard);
    (new_result(&resp, reqs, dial_back_addr.as_ref()), false)
}

/// Validate a dial-data request before sending the payload.
fn validate_dial_data_request(reqs: &[Request], msg: &Message) -> Result<(), String> {
    let Some(proto::message::Msg::DialDataRequest(r)) = &msg.msg else {
        return Ok(());
    };
    let idx = r.addr_idx as usize;
    if idx >= reqs.len() {
        return Err(format!("addr index out of range: {idx} [0-{})", reqs.len()));
    }
    if r.num_bytes > MAX_HANDSHAKE_SIZE_BYTES as u64 {
        return Err(format!("requested data too high: {}", r.num_bytes));
    }
    if !reqs[idx].send_dial_data {
        return Err(format!("low priority addr: {} index {idx}", reqs[idx].addr));
    }
    Ok(())
}

/// Build the result from the response and the observed dial-back address.
fn new_result(
    resp: &DialResponse,
    reqs: &[Request],
    dial_back_addr: Option<&Multiaddr>,
) -> Result<ReachabilityResult, String> {
    let idx = resp.addr_idx as usize;
    if idx >= reqs.len() {
        return Err(format!(
            "addrs index({idx}) greater than len(reqs)({})",
            reqs.len()
        ));
    }
    let addr = reqs[idx].addr.clone();
    let empty = Multiaddr::empty();
    let back = dial_back_addr.unwrap_or(&empty);

    let rch = match resp.raw_dial_status() {
        Some(DialStatus::Ok) => {
            // A successful dial whose address does not match the dial-back
            // address is a bogus response.
            if !are_addrs_consistent(back, &addr) {
                return Err(format!(
                    "invalid response: dialBackAddr: {back}, respAddr: {addr}"
                ));
            }
            Reachability::Public
        }
        Some(DialStatus::EDialBackError) => {
            if !are_addrs_consistent(back, &addr) {
                return Err(format!(
                    "dial-back stream error: dialBackAddr: {back}, respAddr: {addr}"
                ));
            }
            // The dial-back arrived but the server claims it errored. As long
            // as the correct nonce came back, the node is treated as public.
            Reachability::Public
        }
        Some(DialStatus::EDialError) => Reachability::Private,
        // UNUSED and unknown codes discard the response.
        Some(DialStatus::Unused) | None => {
            return Err(format!(
                "invalid response: invalid status code for addr {addr}: {}",
                resp.dial_status
            ));
        }
    };
    Ok(ReachabilityResult {
        addr,
        idx,
        reachability: rch,
        all_addrs_refused: false,
    })
}

/// Write the payload in chunks of `len(data)` (4000 bytes), truncating the
/// final chunk to the remaining byte count.
///
/// The same buffer is truncated in place, so once `remain < data.len()` every
/// later write sends the shortened length; the loop still decrements by the
/// **original** length, which can overshoot past zero and stop. The byte
/// count that reaches the server is what `read_dial_data` accounts for, and a
/// final partial frame plus an empty remainder is exactly what it expects.
/// This mirrors that sequence rather than "sending exactly `num_bytes`".
async fn send_dial_data(
    num_bytes: usize,
    s: &mut crate::Stream,
    msg: &mut Message,
) -> io::Result<()> {
    let mut data = vec![0u8; 4000];
    let full = data.len();
    let mut remain = num_bytes;
    while remain > 0 {
        if remain < data.len() {
            data.truncate(remain);
        }
        let payload = data.clone();
        *msg = Message {
            msg: Some(proto::message::Msg::DialDataResponse(DialDataResponse {
                data: payload,
            })),
        };
        proto::write_msg(s, msg)
            .await
            .map_err(|e| io::Error::other(format!("write failed: {e}")))?;
        remain = remain.saturating_sub(full);
    }
    Ok(())
}

/// Build the dial request message.
fn new_dial_request(reqs: &[Request], nonce: u64) -> Message {
    Message {
        msg: Some(proto::message::Msg::DialRequest(DialRequestMsg {
            addrs: reqs.iter().map(|r| r.addr.to_vec()).collect(),
            nonce,
        })),
    }
}

struct RemoveOnDrop {
    queues: DialBackQueues,
    nonce: u64,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.nonce);
    }
}

/// Read the nonce, hand the connection's local address to the waiting
/// request, and answer `DialBackResponse{}`.
pub(crate) async fn handle_dial_back(node: crate::Node, s: crate::InboundStream) {
    let mut stream = s.stream;
    // This deadline bounds the read and the response write.
    let deadline = tokio::time::Instant::now() + DIAL_BACK_STREAM_TIMEOUT;
    let result = async {
        let msg: proto::DialBack = tokio::time::timeout_at(
            deadline,
            proto::read_msg(&mut stream, DIAL_BACK_MAX_MSG_SIZE),
        )
        .await
        .map_err(|_| "failed to read dialback message: timeout".to_string())?
        .map_err(|e| format!("failed to read dialback message: {e}"))?;
        let nonce = msg.nonce;
        // The channel is looked up **without** removing it: the request
        // deletes the entry when it returns, and a second dial-back for a live
        // nonce must hit the non-blocking send's failure path.
        let sender = node
            .dial_back_queues()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&nonce)
            .cloned();
        let Some(sender) = sender else {
            return Err(format!(
                "dialback received with invalid nonce: local {}, remote {}, nonce {nonce}",
                s.local_addr,
                crate::short_peer_id(&s.peer)
            ));
        };
        // The send must not block: a full channel means a duplicate
        // dial-back.
        if sender.try_send(s.local_addr.clone()).is_err() {
            return Err("multiple dialbacks received".into());
        }
        let res = proto::DialBackResponse {
            status: proto::DialBackStatus::Ok as i32,
        };
        match tokio::time::timeout_at(deadline, proto::write_msg(&mut stream, &res)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("failed to write dialback response: {e}")),
            Err(_) => Err("failed to write dialback response: timeout".into()),
        }
    }
    .await;
    if let Err(err) = result {
        // Failures are logged at debug level before the reset; the error text
        // carries which branch fired.
        tracing::debug!(peer = %crate::short_peer_id(&s.peer), %err, "handleDialBack failed");
    }
    // The reply never needs a clean half-close, so every exit — success
    // included — ends in a reset.
    crate::Stream::reset(stream);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn result_mapping_matches_expected() {
        let reqs = vec![Request {
            addr: ma("/ip4/1.2.3.4/tcp/4001"),
            send_dial_data: true,
        }];
        let resp = DialResponse {
            status: ResponseStatus::Ok as i32,
            addr_idx: 0,
            dial_status: DialStatus::Ok as i32,
        };
        // OK with no dial-back address is a consistency failure.
        assert!(new_result(&resp, &reqs, None).is_err());
        // OK with a matching dial-back address is Public.
        let res = new_result(&resp, &reqs, Some(&ma("/ip4/1.2.3.4/tcp/4001"))).unwrap();
        assert_eq!(res.reachability, Reachability::Public);
        assert_eq!(res.idx, 0);
        // E_DIAL_ERROR is Private without needing a dial-back address.
        let resp = DialResponse {
            status: ResponseStatus::Ok as i32,
            addr_idx: 0,
            dial_status: DialStatus::EDialError as i32,
        };
        assert_eq!(
            new_result(&resp, &reqs, None).unwrap().reachability,
            Reachability::Private
        );
        // E_DIAL_BACK_ERROR still requires a consistent dial-back address.
        let resp = DialResponse {
            status: ResponseStatus::Ok as i32,
            addr_idx: 0,
            dial_status: DialStatus::EDialBackError as i32,
        };
        assert_eq!(
            new_result(&resp, &reqs, Some(&ma("/ip4/1.2.3.4/tcp/4001")))
                .unwrap()
                .reachability,
            Reachability::Public
        );
        assert!(new_result(&resp, &reqs, None).is_err());
    }

    #[test]
    fn dial_data_request_validation_matches_expected() {
        let reqs = vec![
            Request {
                addr: ma("/ip4/1.2.3.4/tcp/4001"),
                send_dial_data: true,
            },
            Request {
                addr: ma("/ip4/1.2.3.4/tcp/4002"),
                send_dial_data: false,
            },
        ];
        let msg = |idx: u32, num: u64| Message {
            msg: Some(proto::message::Msg::DialDataRequest(
                proto::DialDataRequest {
                    addr_idx: idx,
                    num_bytes: num,
                },
            )),
        };
        assert!(validate_dial_data_request(&reqs, &msg(0, 30_000)).is_ok());
        // index out of range
        assert!(validate_dial_data_request(&reqs, &msg(2, 30_000)).is_err());
        // above maxHandshakeSizeBytes
        assert!(validate_dial_data_request(&reqs, &msg(0, 100_001)).is_err());
        // a low-priority address
        assert!(validate_dial_data_request(&reqs, &msg(1, 30_000)).is_err());
    }
}
