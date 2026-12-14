use std::{pin::Pin, time::Duration};

use futures::future;
use libp2p::{
    core::{
        Endpoint, Transport,
        transport::{DialOpts, ListenerId, PortUse, TransportEvent},
    },
    tcp,
};

fn config() -> tcp::Config {
    tcp::Config::default()
        .keepalive(Some(Duration::from_secs(30)))
        .linger(Some(Duration::ZERO))
}

#[tokio::test]
async fn keepalive_is_enabled_on_dialled_and_accepted_sockets() {
    tokio::time::timeout(Duration::from_secs(10), async {
        keepalive_test().await;
    })
    .await
    .expect("TCP keepalive test timed out");
}

async fn keepalive_test() {
    let mut listener = tcp::tokio::Transport::new(config());
    listener
        .listen_on(ListenerId::next(), "/ip4/127.0.0.1/tcp/0".parse().unwrap())
        .unwrap();
    let listen_addr = future::poll_fn(|cx| Pin::new(&mut listener).poll(cx))
        .await
        .into_new_address()
        .unwrap();

    let mut dialer = tcp::tokio::Transport::new(config());
    let dial = dialer
        .dial(
            listen_addr,
            DialOpts {
                role: Endpoint::Dialer,
                port_use: PortUse::New,
            },
        )
        .unwrap();

    let accept = async {
        loop {
            if let TransportEvent::Incoming { upgrade, .. } =
                future::poll_fn(|cx| Pin::new(&mut listener).poll(cx)).await
            {
                return upgrade.await.unwrap();
            }
        }
    };

    let (dialled, accepted) = tokio::join!(dial, accept);
    for stream in [&dialled.unwrap().0, &accepted.0] {
        let socket = socket2::SockRef::from(stream);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.linger().unwrap(), Some(Duration::ZERO));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            assert_eq!(
                socket.tcp_keepalive_time().unwrap(),
                Duration::from_secs(30)
            );
            assert_eq!(
                socket.tcp_keepalive_interval().unwrap(),
                Duration::from_secs(30)
            );
        }
    }
}
