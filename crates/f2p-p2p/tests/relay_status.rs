use std::task::{Context, Poll, Waker};

use libp2p::{
    PeerId,
    core::{ConnectedPoint, Multiaddr},
    identity::Keypair,
    relay,
    swarm::{
        ConnectionId, FromSwarm, NetworkBehaviour, NotifyHandler, ToSwarm,
        behaviour::{ConnectionEstablished, ExternalAddrConfirmed},
    },
};

fn peer() -> PeerId {
    Keypair::generate_ed25519().public().to_peer_id()
}

#[test]
fn external_address_change_does_not_notify_relayed_connections() {
    let mut relay = relay::Behaviour::new(peer(), relay::Config::default());
    let relayed = ConnectedPoint::Listener {
        local_addr: "/ip4/127.0.0.1/tcp/4001/p2p-circuit".parse().unwrap(),
        send_back_addr: "/ip4/127.0.0.1/tcp/5000".parse().unwrap(),
    };
    relay.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
        peer_id: peer(),
        connection_id: ConnectionId::new_unchecked(7),
        endpoint: &relayed,
        failed_addresses: &[],
        other_established: 0,
    }));

    let external: Multiaddr = "/ip4/203.0.113.1/tcp/4001".parse().unwrap();
    relay.on_swarm_event(FromSwarm::ExternalAddrConfirmed(ExternalAddrConfirmed {
        addr: &external,
    }));

    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        relay.poll(&mut cx),
        Poll::Ready(ToSwarm::GenerateEvent(relay::Event::StatusChanged {
            status: relay::Status::Enable,
        }))
    ));
    assert!(relay.poll(&mut cx).is_pending());
}

#[test]
fn external_address_change_does_not_notify_dialer_relayed_connections() {
    let mut relay = relay::Behaviour::new(peer(), relay::Config::default());
    let relayed = ConnectedPoint::Dialer {
        address: "/ip4/198.51.100.2/tcp/4001/p2p-circuit".parse().unwrap(),
        role_override: libp2p::core::Endpoint::Dialer,
        port_use: libp2p::core::transport::PortUse::Reuse,
    };
    relay.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
        peer_id: peer(),
        connection_id: ConnectionId::new_unchecked(8),
        endpoint: &relayed,
        failed_addresses: &[],
        other_established: 0,
    }));

    let external: Multiaddr = "/ip4/203.0.113.1/tcp/4001".parse().unwrap();
    relay.on_swarm_event(FromSwarm::ExternalAddrConfirmed(ExternalAddrConfirmed {
        addr: &external,
    }));

    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        relay.poll(&mut cx),
        Poll::Ready(ToSwarm::GenerateEvent(relay::Event::StatusChanged {
            status: relay::Status::Enable,
        }))
    ));
    assert!(relay.poll(&mut cx).is_pending());
}

#[test]
fn external_address_change_notifies_direct_connections() {
    let mut relay = relay::Behaviour::new(peer(), relay::Config::default());
    let direct = ConnectedPoint::Dialer {
        address: "/ip4/198.51.100.2/udp/4001/quic-v1".parse().unwrap(),
        role_override: libp2p::core::Endpoint::Dialer,
        port_use: libp2p::core::transport::PortUse::Reuse,
    };
    let remote = peer();
    relay.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
        peer_id: remote,
        connection_id: ConnectionId::new_unchecked(9),
        endpoint: &direct,
        failed_addresses: &[],
        other_established: 0,
    }));

    let external: Multiaddr = "/ip4/203.0.113.1/tcp/4001".parse().unwrap();
    relay.on_swarm_event(FromSwarm::ExternalAddrConfirmed(ExternalAddrConfirmed {
        addr: &external,
    }));

    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        relay.poll(&mut cx),
        Poll::Ready(ToSwarm::NotifyHandler {
            peer_id,
            handler: NotifyHandler::One(id),
            ..
        }) if peer_id == remote && id == ConnectionId::new_unchecked(9)
    ));
    assert!(matches!(
        relay.poll(&mut cx),
        Poll::Ready(ToSwarm::GenerateEvent(relay::Event::StatusChanged {
            status: relay::Status::Enable,
        }))
    ));
    assert!(relay.poll(&mut cx).is_pending());
}
