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
};
pub use stun::MappedAddr;
