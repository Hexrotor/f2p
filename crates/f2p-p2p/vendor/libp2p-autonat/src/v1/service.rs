//! go's AutoNAT v1 service, ported from `p2p/host/autonat/svc.go`.
//!
//! go installs `/libp2p/autonat/1.0.0` on the **main** host only when
//! `libp2p.EnableNATService()` is set (`p2p/host/autonat/options.go:62-70`),
//! and performs the dial-back from a **separate** swarm with a throwaway
//! identity (`config/config.go:693-756`). This module is the handler half:
//! the dial policy (`dialpolicy.go`), the rate limiter, and the response
//! semantics. The separate swarm is supplied by the caller through
//! [`Dialer`].
//!
//! Differences from the `request_response`-based [`super::Behaviour`] server:
//!
//! * the observed address is dialled **first** (`svc.go:149-151`), so a
//!   mapping the peer's NAT created for this very connection can prove
//!   reachability even when its advertised listen port is closed;
//! * a failed dial waits for the whole `dialTimeout` before answering
//!   (`svc.go:235-241`), which keeps the service from being used as a port
//!   scanner;
//! * the rate limit is a fixed window reset wholesale every
//!   `throttleResetPeriod + rand*jitter` (`svc.go:281-300`), not a sliding
//!   window;
//! * the dial-back connection is closed on success (`svc.go:244-246`).

use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Mutex,
    time::Duration,
};

use asynchronous_codec::Framed;
use futures::{SinkExt, StreamExt};
use libp2p_core::{Multiaddr, multiaddr::Protocol};
use libp2p_identity::PeerId;
use rand::RngExt;
use web_time::Instant;

use super::proto::{self, structs::message as pb};

/// go's `streamTimeout` (`svc.go:20`).
pub const STREAM_TIMEOUT: Duration = Duration::from_secs(60);

/// go's `maxMsgSize` (`svc.go:25`), excluding the varint length prefix.
pub const MAX_MSG_SIZE: usize = 4096;

/// go's service-side defaults (`options.go:38-52`).
#[derive(Debug, Clone)]
pub struct Config {
    /// `dialTimeout`: one dial-back attempt, including the wait before the
    /// failure response is written.
    pub dial_timeout: Duration,
    /// `maxPeerAddresses`: addresses inspected per request.
    pub max_peer_addresses: usize,
    /// `throttleGlobalMax`: dial-backs per window across all peers; `0` is
    /// unbounded (`options.go:122-127`, `svc.go:211`).
    pub throttle_global_max: usize,
    /// `throttlePeerMax`: dial-backs per window for one peer.
    pub throttle_peer_max: usize,
    /// `throttleResetPeriod`: the whole counter map is cleared this often.
    pub throttle_reset_period: Duration,
    /// `throttleResetJitter`: added to the period, uniform in `[0, jitter)`.
    pub throttle_reset_jitter: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dial_timeout: Duration::from_secs(15),
            max_peer_addresses: 16,
            throttle_global_max: 30,
            throttle_peer_max: 3,
            throttle_reset_period: Duration::from_secs(60),
            throttle_reset_jitter: Duration::from_secs(15),
        }
    }
}

/// The dial-back network, i.e. go's `network.Network` handed to
/// `EnableService(dialer)` (`options.go:56-70`).
///
/// The implementation must use a peerstore and connection set that are
/// **not** the main host's: go refuses a dialer that shares either
/// (`options.go:64-66`), because the service terminates its connection after
/// reporting success.
pub trait Dialer: Send + Sync {
    /// Dial `peer` at `addrs` within `timeout`, returning the address the
    /// connection was established on (`conn.RemoteMultiaddr()`). `None` is
    /// go's error return from `DialPeer`.
    fn dial_back(
        &self,
        peer: PeerId,
        addrs: Vec<Multiaddr>,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Option<Multiaddr>> + Send;
}

/// A non-`OK` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialResponseError {
    pub status: pb::ResponseStatus,
    pub text: &'static str,
}

fn refused(text: &'static str) -> DialResponseError {
    DialResponseError {
        status: pb::ResponseStatus::EDialRefused,
        text,
    }
}

fn bad_request(text: &'static str) -> DialResponseError {
    DialResponseError {
        status: pb::ResponseStatus::EBadRequest,
        text,
    }
}

/// A complete response message.
enum Answer {
    Ok(Multiaddr),
    Err(DialResponseError),
}

impl Answer {
    fn into_proto(self) -> proto::Message {
        let dial_response = match self {
            Answer::Ok(addr) => pb::DialResponse {
                status: Some(pb::ResponseStatus::Ok as i32),
                status_text: None,
                addr: Some(addr.to_vec()),
            },
            Answer::Err(e) => pb::DialResponse {
                status: Some(e.status as i32),
                status_text: Some(e.text.to_string()),
                addr: None,
            },
        };
        proto::Message {
            r#type: Some(pb::MessageType::DialResponse as i32),
            dial: None,
            dial_response: Some(dial_response),
        }
    }
}

/// go's `handleStream` (`svc.go:53-106`), minus the protobuf framing.
///
/// `peer` is `s.Conn().RemotePeer()`; `observed` is
/// `s.Conn().RemoteMultiaddr()`; `local_addrs` is the main host's
/// `Addrs()`, which go reads through `dialPolicy.host.Addrs()`
/// (`dialpolicy.go:33`, `:42`).
pub async fn handle_stream<D: Dialer, S>(
    service: &Service<D>,
    peer: PeerId,
    observed: &Multiaddr,
    local_addrs: &[Multiaddr],
    stream: S,
) where
    S: futures::AsyncRead + futures::AsyncWrite + Unpin + Send,
{
    let mut framed = Framed::new(
        stream,
        prost_codec::Codec::<proto::Message>::new(MAX_MSG_SIZE),
    );
    // `s.SetDeadline(time.Now().Add(streamTimeout))` (`svc.go:67`).
    let deadline = Instant::now() + STREAM_TIMEOUT;

    let Some(Ok(req)) = read_message(&mut framed, deadline).await else {
        return;
    };
    // `if t != pb.Message_DIAL { s.Reset() }` (`svc.go:86-91`).
    //
    // go reads it through `req.GetType()` (`autonat.pb.go:184-189`), whose
    // `Type` field is proto2 `optional` with a default of `Message_DIAL`:
    // a message that omits the field is a dial request, not a non-dial one.
    // Comparing the raw `Option` against `Some(Dial)` would reset exactly
    // those peers.
    let is_dial = match req.r#type {
        None => true,
        Some(t) => t == pb::MessageType::Dial as i32,
    };
    if !is_dial {
        return;
    }

    let answer = service.answer(peer, observed, local_addrs, &req).await;
    let _ = write_message(&mut framed, answer.into_proto(), deadline).await;
    // `defer s.Close()` (`svc.go:68`).
    let _ = SinkExt::close(&mut framed).await;
}

/// The service handler, shared by every inbound stream.
pub struct Service<D> {
    dialer: D,
    config: Config,
    throttle: Mutex<Throttle>,
}

impl<D: Dialer> Service<D> {
    pub fn new(dialer: D, config: Config) -> Self {
        let throttle = Mutex::new(Throttle::new(&config));
        Self {
            dialer,
            config,
            throttle,
        }
    }

    /// go's `Enable` (`svc.go:250-262`): restarts the reset loop, keeping the
    /// counter map.
    pub fn enable(&self, now: Instant) {
        self.throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enable(now);
    }

    /// go's `Disable` (`svc.go:264-274`): stops the reset loop, keeping the
    /// counter map.
    pub fn disable(&self) {
        self.throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disable();
    }

    /// go's `handleStream` → `handleDial` → `doDial` (`svc.go:108-247`).
    async fn answer(
        &self,
        peer: PeerId,
        observed: &Multiaddr,
        local_addrs: &[Multiaddr],
        req: &proto::Message,
    ) -> Answer {
        // `mpi := req.GetDial().GetPeer()`; a nil or id-less PeerInfo is
        // `missing peer info` (`svc.go:109-111`).
        let Some(dial) = req.dial.as_ref() else {
            return Answer::Err(bad_request("missing peer info"));
        };
        let Some(peer_info) = dial.peer.as_ref() else {
            return Answer::Err(bad_request("missing peer info"));
        };
        let requested: Vec<Multiaddr> = peer_info
            .addrs
            .iter()
            .filter_map(|a| Multiaddr::try_from(a.clone()).ok())
            .collect();
        let addrs = match prepare_dial(
            peer,
            observed,
            peer_info.id.as_deref(),
            &requested,
            local_addrs,
            self.config.max_peer_addresses,
        ) {
            Ok(addrs) => addrs,
            Err(e) => return Answer::Err(e),
        };

        // `doDial`'s rate limit (`svc.go:207-221`).
        if !self.throttle.lock().unwrap_or_else(|e| e.into_inner()).check_and_record(
            peer,
            &self.config,
            Instant::now(),
        ) {
            return Answer::Err(refused("too many dials"));
        }

        let ctx_start = Instant::now();
        match self.dialer.dial_back(peer, addrs, self.config.dial_timeout).await {
            Some(addr) => Answer::Ok(addr),
            None => {
                // "wait for the context to timeout to avoid leaking timing
                // information; this renders the service ineffective as a port
                // scanner" (`svc.go:238-240`).
                let elapsed = ctx_start.elapsed();
                if elapsed < self.config.dial_timeout {
                    futures_timer::Delay::new(self.config.dial_timeout - elapsed).await;
                }
                Answer::Err(DialResponseError {
                    status: pb::ResponseStatus::EDialError,
                    text: "dial failed",
                })
            }
        }
    }
}

/// go's `handleDial` validation and address list construction
/// (`svc.go:108-205`), without the dial itself.
pub fn prepare_dial(
    peer: PeerId,
    observed: &Multiaddr,
    msg_peer_id: Option<&[u8]>,
    requested: &[Multiaddr],
    local_addrs: &[Multiaddr],
    max_peer_addresses: usize,
) -> Result<Vec<Multiaddr>, DialResponseError> {
    if let Some(raw) = msg_peer_id {
        let id = PeerId::try_from(raw.to_vec()).map_err(|_| bad_request("bad peer id"))?;
        if id != peer {
            return Err(bad_request("peer id mismatch"));
        }
    }
    // `dialPolicy.skipDial(obsaddr)` (`svc.go:131-137`).
    if skip_dial(observed, local_addrs) {
        return Err(refused(
            "refusing to dial peer with blocked observed address",
        ));
    }
    let Some(host_ip) = observed.iter().next() else {
        return Err(DialResponseError {
            status: pb::ResponseStatus::EInternalError,
            text: "expected an IP address",
        });
    };
    if !matches!(host_ip, Protocol::Ip4(_) | Protocol::Ip6(_)) {
        return Err(DialResponseError {
            status: pb::ResponseStatus::EInternalError,
            text: "expected an IP address",
        });
    }
    // `addrs = append(addrs, obsaddr)` (`svc.go:149-151`).
    let mut addrs = vec![observed.clone()];
    for addr in requested {
        let Some(first) = addr.iter().next() else {
            continue;
        };
        // Replace the requested IP with the observed one so only the
        // transports/ports are kept (`svc.go:160-174`).
        let addr = if first == host_ip {
            addr.clone()
        } else {
            if !matches!(first, Protocol::Ip4(_) | Protocol::Ip6(_)) {
                continue;
            }
            let mut replaced = Multiaddr::empty().with(host_ip.clone());
            for p in addr.iter().skip(1) {
                replaced.push(p);
            }
            replaced
        };
        if skip_dial(&addr, local_addrs) {
            continue;
        }
        if addrs.iter().any(|a| a == &addr) {
            continue;
        }
        addrs.push(addr);
        if addrs.len() >= max_peer_addresses {
            break;
        }
    }
    Ok(addrs)
}

/// go's `dialPolicy.skipDial` (`dialpolicy.go:21-53`) with
/// `allowSelfDials = false`, the value every production configuration has.
pub fn skip_dial(addr: &Multiaddr, local_addrs: &[Multiaddr]) -> bool {
    if addr.iter().any(|p| matches!(p, Protocol::P2pCircuit)) {
        return true;
    }
    if !is_public_addr(addr) {
        return true;
    }
    let Some(ip) = to_ip(addr) else {
        return true;
    };
    local_addrs.iter().any(|local| to_ip(local) == Some(ip))
}

/// go's `manet.IsPublicAddr` (`go-multiaddr/net/private.go:116-167`).
///
/// go's callback returns `false` for every component it inspects, so only the
/// **first** address component decides — except `/ip6zone`, which is skipped.
pub fn is_public_addr(addr: &Multiaddr) -> bool {
    for p in addr.iter() {
        match p {
            Protocol::Ip6zone(_) => continue,
            Protocol::Ip4(ip) => return !in_net4(&ip, &PRIVATE4) && !in_net4(&ip, &UNROUTABLE4),
            Protocol::Ip6(ip) => {
                return in_net6(&ip, &GLOBAL_UNICAST6) && !in_net6(&ip, &UNROUTABLE6)
                    || in_net6(&ip, &NAT64);
            }
            Protocol::Dns(s) | Protocol::Dns4(s) | Protocol::Dns6(s) | Protocol::Dnsaddr(s) => {
                // go's `isSubdomain` is case-sensitive: the raw component
                // value is compared (`private.go:66-76`, `:172-175`).
                let name = s.as_ref();
                if is_subdomain(name, ".localhost") {
                    return false;
                }
                if UNRESOLVABLE_DOMAINS
                    .iter()
                    .any(|parent| is_subdomain(name, parent))
                {
                    return false;
                }
                return !PRIVATE_USE_DOMAINS
                    .iter()
                    .any(|parent| is_subdomain(name, parent));
            }
            _ => return false,
        }
    }
    false
}

/// go's `manet.ToIP` (`convert.go:138-152`): the first IP component, but only
/// while every preceding component is `/ip6zone`.
pub fn to_ip(addr: &Multiaddr) -> Option<std::net::IpAddr> {
    for p in addr.iter() {
        match p {
            Protocol::Ip6zone(_) => continue,
            Protocol::Ip4(ip) => return Some(ip.into()),
            Protocol::Ip6(ip) => return Some(ip.into()),
            _ => return None,
        }
    }
    None
}

fn is_subdomain(child: &str, parent: &str) -> bool {
    child.ends_with(parent) || child == &parent[1..]
}

const PRIVATE4: [(Ipv4Addr, u8); 6] = [
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
];

const UNROUTABLE4: [(Ipv4Addr, u8); 10] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(192, 0, 0, 0), 26),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::new(255, 255, 255, 255), 32),
];

const UNROUTABLE6: [(&Ipv6Addr, u8); 2] = [
    (&Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
    (&Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0), 32),
];

const GLOBAL_UNICAST6: [(&Ipv6Addr, u8); 1] = [(&Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3)];

const NAT64: [(&Ipv6Addr, u8); 2] = [
    (&Ipv6Addr::new(0x0064, 0xff9b, 0x0001, 0, 0, 0, 0, 0), 48),
    (&Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0, 0), 96),
];

const UNRESOLVABLE_DOMAINS: [&str; 3] = [".in-addr.arpa", ".ip6.arpa", ".invalid"];
const PRIVATE_USE_DOMAINS: [&str; 3] = [".home.arpa", ".local", ".test"];

fn in_net4(ip: &Ipv4Addr, nets: &[(Ipv4Addr, u8)]) -> bool {
    let ip = u32::from(*ip);
    nets.iter().any(|(net, len)| {
        let mask = if *len == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(*len))
        };
        ip & mask == u32::from(*net) & mask
    })
}

fn in_net6(ip: &Ipv6Addr, nets: &[(&Ipv6Addr, u8)]) -> bool {
    let ip = u128::from(*ip);
    nets.iter().any(|(net, len)| {
        let len = u32::from(*len);
        let mask = if len == 0 {
            0
        } else {
            u128::MAX << (128 - len)
        };
        ip & mask == u128::from(**net) & mask
    })
}

/// go's rate limiter (`svc.go:37-40`, `:207-221`, `:281-300`).
#[derive(Debug)]
pub struct Throttle {
    reqs: HashMap<PeerId, usize>,
    global: usize,
    /// `None` while the service is disabled. go's reset loop is a goroutine
    /// that `Enable` starts and `Disable` stops (`svc.go:250-274`,
    /// `:281-300`), so the counters **freeze** across a disabled period and a
    /// re-enable arms a fresh full period — they are not cleared by wall
    /// clock.
    window_end: Option<Instant>,
    period: Duration,
    jitter: Duration,
}

impl Throttle {
    pub fn new(config: &Config) -> Self {
        Self {
            reqs: HashMap::new(),
            global: 0,
            // go arms the first timer with the plain period; jitter applies
            // only to subsequent windows (`svc.go:284-295`), and the service
            // is enabled at construction (`autonat.go:98`).
            window_end: Some(Instant::now() + config.throttle_reset_period),
            period: config.throttle_reset_period,
            jitter: config.throttle_reset_jitter,
        }
    }

    /// go's `Enable` (`svc.go:250-262`): `background` starts a new timer at
    /// `now + throttleResetPeriod`, leaving the counter map untouched.
    pub fn enable(&mut self, now: Instant) {
        self.window_end = Some(now + self.period);
    }

    /// go's `Disable` (`svc.go:264-274`): the background goroutine exits, so
    /// nothing resets the counters until the next `Enable`.
    pub fn disable(&mut self) {
        self.window_end = None;
    }

    /// `true` when the request may be served. Rolling the window lazily is
    /// observationally identical to go's reset loop **while enabled**.
    pub fn check_and_record(&mut self, peer: PeerId, config: &Config, now: Instant) -> bool {
        // go's background goroutine (`svc.go:284-300`): the first timer is
        // armed with the plain period, and each fire re-arms at
        // `fire + period + int64(rand.Float32()*jitter)`. Advancing the
        // boundary chain reproduces that schedule without a task.
        if let Some(mut end) = self.window_end {
            while now >= end {
                self.reqs.clear();
                self.global = 0;
                let jitter = (rand::rng().random::<f32>() * self.jitter.as_nanos() as f32) as i64;
                end = end + self.period + Duration::from_nanos(jitter as u64);
            }
            self.window_end = Some(end);
        }
        let count = self.reqs.get(&peer).copied().unwrap_or(0);
        if count >= config.throttle_peer_max
            || (config.throttle_global_max > 0 && self.global >= config.throttle_global_max)
        {
            return false;
        }
        self.reqs.insert(peer, count + 1);
        self.global += 1;
        true
    }
}

async fn read_message<S>(
    framed: &mut Framed<S, prost_codec::Codec<proto::Message>>,
    deadline: Instant,
) -> Option<Result<proto::Message, prost_codec::Error>>
where
    S: futures::AsyncRead + futures::AsyncWrite + Unpin,
{
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .unwrap_or_default();
    let fut = framed.next();
    futures::pin_mut!(fut);
    let timer = futures_timer::Delay::new(remaining);
    match futures::future::select(fut, timer).await {
        futures::future::Either::Left((item, _)) => item,
        futures::future::Either::Right(_) => None,
    }
}

async fn write_message<S>(
    framed: &mut Framed<S, prost_codec::Codec<proto::Message>>,
    msg: proto::Message,
    deadline: Instant,
) -> Option<()>
where
    S: futures::AsyncRead + futures::AsyncWrite + Unpin,
{
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .unwrap_or_default();
    let fut = framed.send(msg);
    futures::pin_mut!(fut);
    let timer = futures_timer::Delay::new(remaining);
    match futures::future::select(fut, timer).await {
        futures::future::Either::Left((res, _)) => res.ok(),
        futures::future::Either::Right(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    fn random_peer() -> PeerId {
        // A fresh ed25519 keypair per call, without depending on the
        // `libp2p-identity/rand` feature (`ed25519_from_bytes` is always
        // available when ed25519 is on).
        let mut seed = [0u8; 32];
        rand::fill(&mut seed);
        let key = libp2p_identity::Keypair::ed25519_from_bytes(seed).unwrap();
        PeerId::from_public_key(&key.public())
    }

    #[test]
    fn is_public_addr_matches_go() {
        // `private.go:12-30` and `:34-49`.
        let cases: &[(&str, bool)] = &[
            ("/ip4/127.0.0.1/tcp/1", false),
            ("/ip4/10.1.2.3/tcp/1", false),
            ("/ip4/100.64.0.1/tcp/1", false),
            ("/ip4/172.16.5.5/tcp/1", false),
            ("/ip4/192.168.1.1/tcp/1", false),
            ("/ip4/169.254.1.1/tcp/1", false),
            ("/ip4/0.0.0.0/tcp/1", false),
            ("/ip4/192.0.2.1/tcp/1", false),
            ("/ip4/203.0.113.9/tcp/1", false),
            ("/ip4/224.0.0.1/tcp/1", false),
            ("/ip4/1.1.1.1/tcp/1", true),
            ("/ip4/8.8.8.8/tcp/1", true),
            // 192.0.0.9 and 192.0.0.10 are the two routable addresses in
            // 192.0.0.0/24, but `IsPublicAddr` only consults UNROUTABLE4's
            // 192.0.0.0/26, which excludes them from nothing: /26 covers
            // .0-.63, so these *are* covered. go therefore reports false.
            ("/ip4/192.0.0.9/tcp/1", false),
            ("/ip6/::1/tcp/1", false),
            ("/ip6/fc00::1/tcp/1", false),
            ("/ip6/fe80::1/tcp/1", false),
            ("/ip6/2606:4700::1111/tcp/1", true),
            ("/ip6/2001:db8::1/tcp/1", false),
            ("/dns4/example.com/tcp/1", true),
            ("/dns4/foo.local/tcp/1", false),
            ("/dns4/localhost/tcp/1", false),
            ("/dns4/foo.invalid/tcp/1", false),
            ("/dns4/foo.home.arpa/tcp/1", false),
            ("/dns/example.org/tcp/1", true),
        ];
        for (a, expected) in cases {
            assert_eq!(is_public_addr(&addr(a)), *expected, "{a}");
        }
    }

    #[test]
    fn skip_dial_matches_go_dial_policy() {
        // Private and circuit addresses are refused (`dialpolicy.go:22-25`,
        // `:32-35`); a public address equal to one of our own is refused too
        // (`:41-50`).
        let local = vec![addr("/ip4/203.0.113.7/tcp/4001")];
        assert!(skip_dial(&addr("/ip4/10.0.0.1/tcp/1"), &local));
        assert!(skip_dial(&addr("/ip4/1.1.1.1/tcp/1/p2p-circuit"), &local));
        assert!(!skip_dial(&addr("/ip4/1.1.1.1/tcp/1"), &local));
        // Our own IP is skipped even though it is public in this fixture.
        assert!(skip_dial(&addr("/ip4/203.0.113.7/tcp/9"), &local));
    }

    #[test]
    fn prepare_dial_puts_observed_first_and_replaces_ips() {
        let peer = random_peer();
        let observed = addr("/ip4/1.1.1.1/tcp/5000");
        let requested = vec![
            // Same IP, different port: kept.
            addr("/ip4/1.1.1.1/tcp/6000"),
            // Different IP: rewritten onto the observed IP, then kept, because
            // `skipDial` only sees the rewritten address (`svc.go:160-181`).
            addr("/ip4/2.2.2.2/tcp/7000"),
            // Duplicate of the observed address.
            addr("/ip4/1.1.1.1/tcp/5000"),
            // A private IP is rewritten too, so it becomes dialable as well.
            addr("/ip4/10.0.0.1/tcp/8000"),
            // Circuit addresses are skipped after rewriting (`dialpolicy.go:22-26`).
            addr("/ip4/1.1.1.1/tcp/9000/p2p-circuit"),
        ];
        let local: Vec<Multiaddr> = Vec::new();
        let got = prepare_dial(peer, &observed, None, &requested, &local, 16).unwrap();
        assert_eq!(
            got,
            vec![
                observed.clone(),
                addr("/ip4/1.1.1.1/tcp/6000"),
                addr("/ip4/1.1.1.1/tcp/7000"),
                addr("/ip4/1.1.1.1/tcp/8000"),
            ]
        );
    }

    #[test]
    fn prepare_dial_rejects_bad_requests() {
        let peer = random_peer();
        let observed = addr("/ip4/1.1.1.1/tcp/5000");
        let local: Vec<Multiaddr> = Vec::new();

        // A mismatched peer id is `E_BAD_REQUEST` (`svc.go:113-123`).
        let other = random_peer();
        let err = prepare_dial(
            peer,
            &observed,
            Some(&other.to_bytes()),
            &[],
            &local,
            16,
        )
        .unwrap_err();
        assert_eq!(err.status, pb::ResponseStatus::EBadRequest);

        // A private observed address is `E_DIAL_REFUSED` (`svc.go:131-137`).
        let err = prepare_dial(
            peer,
            &addr("/ip4/10.0.0.1/tcp/5000"),
            None,
            &[],
            &local,
            16,
        )
        .unwrap_err();
        assert_eq!(err.status, pb::ResponseStatus::EDialRefused);
    }

    #[test]
    fn throttle_is_a_fixed_window() {
        // Period 60 s, jitter 0, global 5, per-peer 3 (`options.go:38-52`).
        let config = Config {
            throttle_global_max: 5,
            throttle_peer_max: 3,
            throttle_reset_period: Duration::from_secs(60),
            throttle_reset_jitter: Duration::ZERO,
            ..Config::default()
        };
        let mut throttle = Throttle::new(&config);
        let start = throttle.window_end.unwrap() - Duration::from_secs(60);
        let a = random_peer();
        let b = random_peer();
        for i in 0..3 {
            assert!(throttle.check_and_record(a, &config, start), "a #{i}");
        }
        // The fourth request for the same peer is refused (`svc.go:208-218`).
        assert!(!throttle.check_and_record(a, &config, start));
        assert!(throttle.check_and_record(b, &config, start));
        assert!(throttle.check_and_record(b, &config, start));
        // Global budget of 5 is now exhausted.
        assert!(!throttle.check_and_record(b, &config, start));
        // The next window starts clean; go clears the whole map
        // (`svc.go:289-293`).
        let next = start + Duration::from_secs(60);
        assert!(throttle.check_and_record(a, &config, next));
    }

    #[test]
    fn throttle_freezes_while_the_service_is_disabled() {
        // go's reset loop is a goroutine that `Disable` stops and `Enable`
        // restarts (`svc.go:250-300`): the counter map survives the toggle, so
        // a request recorded before the disable still counts after a re-enable
        // arms a fresh period.
        let config = Config {
            throttle_global_max: 0,
            throttle_peer_max: 3,
            throttle_reset_period: Duration::from_secs(60),
            throttle_reset_jitter: Duration::ZERO,
            ..Config::default()
        };
        let mut throttle = Throttle::new(&config);
        let start = throttle.window_end.unwrap() - Duration::from_secs(60);
        let a = random_peer();
        assert!(throttle.check_and_record(a, &config, start));
        assert!(throttle.check_and_record(a, &config, start));
        assert!(throttle.check_and_record(a, &config, start));

        // `Disable`: the loop is gone, so wall-clock time passing clears
        // nothing.
        throttle.disable();
        let later = start + Duration::from_secs(3600);
        assert!(!throttle.check_and_record(a, &config, later));

        // `Enable` at `later` arms `later + period`; the third counter is
        // still there, so the peer is still throttled.
        throttle.enable(later);
        assert!(!throttle.check_and_record(a, &config, later));
        // Only the new window clears it.
        assert!(throttle.check_and_record(
            a,
            &config,
            later + Duration::from_secs(60)
        ));
    }
}
