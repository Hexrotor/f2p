//! Stream handling: registering per-protocol handlers and opening streams,
//! as an async API.
//!
//! A server registers the handlers; a client opens streams, which dials first
//! when there is no usable connection.
//!
//! Whether a stream may ride a circuit is the caller's choice at the call
//! site: a limited (relayed) connection is not selected by default; when the
//! relay policy allows it, the stream may ride a circuit. rust-libp2p has no
//! stream crate in the 0.57 line, so this module is the behaviour + handler
//! pair with that shape: a per-protocol inbound queue and an outbound open
//! that selects a connection by peer and relay-ness.
//!
//! Split by role:
//! - `stream` — the [`Stream`] handle the caller reads and writes;
//! - `inbound` — [`InboundStream`] / [`InboundStreams`], the accept side;
//! - `handler` — the `ConnectionHandler` that negotiates one substream;
//! - `behaviour` — the `NetworkBehaviour` that owns connections and queues.

mod behaviour;
mod handler;
mod inbound;
mod shared;
// The module and the type share a name; the file is `stream/stream.rs` so the
// type lives beside its siblings rather than one directory up.
#[allow(clippy::module_inception)]
mod stream;

pub use behaviour::RawStreams;
pub use inbound::{InboundStream, InboundStreams};
pub use stream::Stream;

/// Inbound queue depth per protocol.
const INBOUND_QUEUE: usize = 32;
