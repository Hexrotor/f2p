//! Address discovery and UDP hole-punch primitives.

pub mod direct;
pub mod error;
pub mod nat;
pub mod socket;
pub mod strategy;
pub mod stun;

pub use direct::{
    ALPN, DirectEndpoint, QuicStream, STREAM_CONTROL, STREAM_DATA, STREAM_DATA_ZSTD, TOKEN_LEN,
    accept_stream, open_stream, session_token,
};
pub use error::{Error, Result};
pub use nat::{NatInfo, detect};
pub use quinn::Connection as QuicConnection;
pub use socket::{
    BOTH_EASY_SOCKETS, DEFAULT_STUN_SERVERS, EASY_PORT_OFFSET, PUNCH_TIMEOUT, SYM_TO_CONE_SOCKETS,
    SocketArray, create_punch_socket, make_punch_packet, parse_punch_packet,
};
pub use strategy::{
    MAX_PUNCH_DATAGRAMS, PunchedSocket, RELAYED_PUNCH_DATAGRAMS, punch_both_easy,
    punch_both_easy_with_budget, punch_cone_to_cone, punch_cone_to_sym,
    punch_cone_to_sym_with_budget, punch_sym_to_cone, punch_sym_to_cone_with_budget,
    rendezvous_port,
};
pub use stun::MappedAddr;

#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        net::SocketAddr,
        sync::atomic::{AtomicU16, Ordering},
    };

    use tokio::net::UdpSocket;

    const PORT_START: u16 = 30_000;
    const PORT_COUNT: u16 = 2_768;
    static NEXT: AtomicU16 = AtomicU16::new(0);

    /// Binds a loopback socket from a low port range, outside the OS ephemeral
    /// range, so parallel tests cannot collide with wildcard ephemeral sockets.
    pub(crate) async fn bind_loopback() -> UdpSocket {
        for _ in 0..PORT_COUNT {
            let offset = NEXT.fetch_add(1, Ordering::Relaxed) % PORT_COUNT;
            let address = SocketAddr::from(([127, 0, 0, 1], PORT_START + offset));
            if let Ok(socket) = UdpSocket::bind(address).await {
                return socket;
            }
        }
        panic!("no free loopback port in the test range");
    }
}
