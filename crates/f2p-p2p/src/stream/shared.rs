//! State shared between the behaviour, every connection handler and every
//! [`crate::Stream`].

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use libp2p::StreamProtocol;
use tokio::sync::mpsc;

use crate::stream::InboundStream;

pub struct Shared {
    /// `SetStreamHandler` registrations, by protocol.
    pub inbound: HashMap<StreamProtocol, mpsc::Sender<InboundStream>>,
    /// Registration generation per protocol, see [`crate::InboundStreams`]'s
    /// `Drop`.
    pub generations: HashMap<StreamProtocol, u64>,
    /// Source of the generation counter above.
    pub next_generation: u64,
    /// Open streams per **connection**. The conn manager sorts trim
    /// candidates by the stream count summed over a peer's connections, while
    /// the connection stats report the count for one connection; keying by
    /// connection serves both, and the per-peer total is a sum the caller can
    /// take.
    pub counts: Arc<Mutex<HashMap<libp2p::swarm::ConnectionId, usize>>>,
    /// The resource manager, so an outbound stream is charged the moment it
    /// is negotiated. The open is charged before the negotiation, i.e. every
    /// outbound stream counts against the peer, transient and system budgets.
    pub rcmgr: Option<Arc<crate::rcmgr::ResourceManager>>,
    /// Actor command sender, so a [`crate::Stream`] can ask for its
    /// connection's facts. `None` when the behaviour is built without an
    /// actor, e.g. in unit tests.
    pub command_tx: Option<mpsc::Sender<crate::command::Command>>,
}

impl Shared {
    pub fn lock(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
        shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The protocol set `listen_protocol` reports. Closed receivers are pruned
    /// here, which is how a dropped [`crate::InboundStreams`] stops being
    /// advertised.
    pub fn protocols(&mut self) -> Vec<StreamProtocol> {
        self.inbound.retain(|_, tx| !tx.is_closed());
        self.inbound.keys().cloned().collect()
    }
}
