//! Loopback forwarding through a client and server to TCP and UDP echo targets.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::Duration,
};

use f2p_config::{
    ClientConfig, CommonConfig, Config, LocalServiceConfig, ServerConfig, ServiceConfig,
};
use f2p_core::{Client, ClientOptions, Error, Server, ServerOptions};
use f2p_net::{DhtConfig, HostOptions, PeerInfo};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    time::{sleep, timeout},
};

const PROTOCOL: &str = "f2p-forward/0.2.0";

fn private_host(bootstrap: Vec<PeerInfo>) -> HostOptions {
    HostOptions {
        bootstrap,
        dht: DhtConfig::private("/f2p-loopback").server(),
    }
}

async fn wait_listen_addrs(node: &f2p_net::Node) -> Vec<f2p_net::Multiaddr> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let addrs = node.listen_addrs().await.unwrap();
        if !addrs.is_empty() {
            return addrs;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the server never reported a listen address"
        );
        sleep(Duration::from_millis(25)).await;
    }
}

async fn bind_pair() -> (TcpListener, UdpSocket) {
    // Windows can reserve different port ranges for UDP and TCP, including
    // large blocks of the ephemeral range. Probe explicit loopback ports
    // instead of asking either allocator for a random port.
    static NEXT_OFFSET: AtomicU16 = AtomicU16::new(0);
    let mut last_error = None;
    for _ in 0..2000 {
        let offset = NEXT_OFFSET.fetch_add(1, Ordering::Relaxed) % 10000;
        let addr = SocketAddr::from(([127, 0, 0, 1], 20_000 + offset));
        let tcp = match TcpListener::bind(addr).await {
            Ok(tcp) => tcp,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        match UdpSocket::bind(addr).await {
            Ok(udp) => return (tcp, udp),
            Err(error) => last_error = Some(error),
        }
    }
    panic!(
        "could not reserve a loopback port for both TCP and UDP: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no port available".to_string())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn separate_tcp_and_udp_services() {
    forward_echo(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_port_tcp_and_udp_recover_after_disconnect() {
    forward_echo(true).await;
}

async fn password_pair(
    password: &str,
) -> (
    Client,
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<f2p_core::Result<()>>,
) {
    let common = CommonConfig {
        protocol: PROTOCOL.into(),
        listen: vec!["/ip4/127.0.0.1/tcp/0".into()],
        ..CommonConfig::default()
    };
    let server = Server::start_with(
        Config {
            is_server: true,
            server: ServerConfig {
                password_hash: f2p_config::hash_password("expected").unwrap(),
                ..ServerConfig::with_examples()
            },
            common: common.clone(),
            ..Config::default()
        },
        ServerOptions {
            host: private_host(Vec::new()),
            ..ServerOptions::default()
        },
    )
    .await
    .unwrap();
    let peer = server.node().peer_id();
    let addrs = wait_listen_addrs(server.node()).await;
    let stop = server.cancel_token();
    let task = tokio::spawn(server.run());
    let client = Client::start(
        Config {
            client: ClientConfig {
                password: password.into(),
                ..ClientConfig::with_examples(peer.to_string())
            },
            common,
            ..Config::default()
        },
        ClientOptions {
            password_prompt: Some(Arc::new(|| -> std::io::Result<Option<String>> {
                panic!("configured credentials must not prompt")
            })),
            server_addrs: Some(addrs.clone()),
            host: private_host(vec![PeerInfo::new(peer, addrs)]),
            ..ClientOptions::default()
        },
    )
    .await
    .unwrap();
    (client, stop, task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_wait_keeps_the_heartbeat_joinable() {
    let (client, stop, task) = password_pair("expected").await;
    let session = timeout(Duration::from_secs(45), client.connect_once())
        .await
        .unwrap()
        .unwrap();
    // Poll once, then drop the pending wait as Client::run does at shutdown.
    tokio::select! {
        biased;
        result = session.wait_closed() => panic!("unexpected shutdown: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    session.cancel();
    timeout(Duration::from_secs(5), session.wait_closed())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        session
            .open_data_stream(&LocalServiceConfig::default(), "tcp")
            .await,
        Err(Error::ControlClosed(_))
    ));
    stop.cancel();
    timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_configured_password_ends_run_without_prompting() {
    let (client, stop, task) = password_pair("wrong-configured-password").await;
    let error = timeout(Duration::from_secs(45), client.run())
        .await
        .expect("client retried a rejected configured password")
        .unwrap_err();
    stop.cancel();
    timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(error, Error::Authentication(_)), "{error}");
    assert!(!error.to_string().contains("wrong-configured-password"));
}

async fn forward_echo(shared: bool) {
    let (echo, udp_echo) = bind_pair().await;
    let echo_addr = echo.local_addr().unwrap();
    let echo_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = echo.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    });

    let udp_echo_addr = udp_echo.local_addr().unwrap();
    let udp_echo_task = tokio::spawn(async move {
        let mut buffer = [0u8; 2048];
        loop {
            let Ok((length, peer)) = udp_echo.recv_from(&mut buffer).await else {
                return;
            };
            let _ = udp_echo.send_to(&buffer[..length], peer).await;
        }
    });

    let (tcp_port, udp_port) = bind_pair().await;
    let local_addr = tcp_port.local_addr().unwrap().to_string();
    let udp_local = udp_port.local_addr().unwrap();

    let mut server_config = Config {
        is_server: true,
        server: ServerConfig {
            password_hash: String::new(),
            compress: true,
            services: vec![
                ServiceConfig {
                    name: "echo".into(),
                    target: echo_addr.to_string(),
                    password: "echo-pin".into(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into()],
                    enabled: true,
                    compress: None,
                },
                ServiceConfig {
                    name: "echo-udp".into(),
                    target: udp_echo_addr.to_string(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["udp".into()],
                    enabled: true,
                    compress: None,
                },
            ],
        },
        common: CommonConfig {
            protocol: PROTOCOL.into(),
            listen: vec!["/ip4/127.0.0.1/tcp/0".into()],
            ..CommonConfig::default()
        },
        ..Config::default()
    };
    if shared {
        server_config.server.password_hash = f2p_config::hash_password("connection-pin").unwrap();
        server_config.server.services.truncate(1);
        server_config.server.services[0].protocol.push("udp".into());
    }
    server_config.prepare().unwrap();
    let server_id = server_config.identity.peer_id.clone();

    let mut client_config = Config {
        is_server: false,
        client: ClientConfig {
            server_id,
            password: Default::default(),
            password_env: None,
            password_file: None,
            server_addrs: Vec::new(),
            services: vec![
                LocalServiceConfig {
                    name: "echo".into(),
                    local: local_addr.clone(),
                    password: "echo-pin".into(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into()],
                    enabled: true,
                },
                LocalServiceConfig {
                    name: "echo-udp".into(),
                    local: udp_local.to_string(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["udp".into()],
                    enabled: true,
                },
            ],
        },
        common: CommonConfig {
            protocol: PROTOCOL.into(),
            listen: vec!["/ip4/127.0.0.1/tcp/0".into()],
            ..CommonConfig::default()
        },
        ..Config::default()
    };
    if shared {
        client_config.client.password = "connection-pin".into();
        client_config.client.services.truncate(1);
        client_config.client.services[0].protocol.push("udp".into());
    }
    client_config.prepare().unwrap();

    let server = Server::start_with(
        server_config,
        ServerOptions {
            host: private_host(Vec::new()),
            ..ServerOptions::default()
        },
    )
    .await
    .unwrap();

    let server_node = server.node().clone();
    let server_addrs = wait_listen_addrs(&server_node).await;
    let server_peer = server_node.peer_id();
    let stop_server = server.cancel_token();
    let server_task = tokio::spawn(server.run());

    let ready = Arc::new(tokio::sync::Notify::new());
    let ready_notify = ready.clone();
    let ready_connected = Arc::new(AtomicBool::new(false));
    let ready_flag = ready_connected.clone();
    let callback_target: std::net::SocketAddr = local_addr.parse().unwrap();
    let client = Client::start(
        client_config,
        ClientOptions {
            password: None,
            password_prompt: None,
            server_addrs: Some(server_addrs.clone()),
            host: private_host(vec![PeerInfo::new(server_peer, server_addrs)]),
            on_ready: Some(Arc::new(move |config: &Config| {
                assert!(config.client.services.iter().any(|service| service.enabled));
                let connected = std::net::TcpStream::connect_timeout(
                    &callback_target,
                    Duration::from_millis(500),
                )
                .is_ok();
                ready_flag.store(connected, Ordering::SeqCst);
                ready_notify.notify_one();
            })),
        },
    )
    .await
    .unwrap();
    drop((tcp_port, udp_port));
    let stop_client = client.cancel_token();
    let client_peer = client.node().peer_id();
    let client_task = tokio::spawn(client.run());

    let target: std::net::SocketAddr = local_addr.parse().unwrap();
    timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("ready callback did not run");
    assert!(
        ready_connected.load(Ordering::SeqCst),
        "ready callback ran before the local listeners were available"
    );

    let mut connection = TcpStream::connect(target).await.unwrap();
    connection.write_all(b"hello").await.unwrap();
    let mut greeting = [0u8; 5];
    connection.read_exact(&mut greeting).await.unwrap();
    assert_eq!(&greeting, b"hello");

    let payload = vec![b'a'; 100_000];
    connection.write_all(&payload).await.unwrap();
    let mut echoed = vec![0u8; payload.len()];
    connection.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, payload);

    let udp_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut udp_reply = [0u8; 16];
    let mut udp_result = None;
    for _ in 0..50 {
        udp_client.send_to(b"udp-hello", udp_local).await.unwrap();
        if let Ok(Ok((length, _))) = timeout(
            Duration::from_millis(100),
            udp_client.recv_from(&mut udp_reply),
        )
        .await
        {
            udp_result = Some(udp_reply[..length].to_vec());
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(udp_result.as_deref(), Some(b"udp-hello".as_slice()));

    if shared {
        server_node.disconnect(client_peer).await.unwrap();
        let read = timeout(Duration::from_secs(15), connection.read(&mut greeting))
            .await
            .expect("old TCP connection survived disconnect");
        assert!(!matches!(read, Ok(n) if n > 0));

        // Keep the original UDP source port. A delayed reply to a previous
        // packet must not count as recovery on the replacement session.
        timeout(Duration::from_secs(45), async {
            loop {
                udp_client
                    .send_to(b"after-reconnect", udp_local)
                    .await
                    .unwrap();
                if let Ok(Ok((length, _))) = timeout(
                    Duration::from_millis(250),
                    udp_client.recv_from(&mut udp_reply),
                )
                .await
                    && &udp_reply[..length] == b"after-reconnect"
                {
                    break;
                }
            }
            let mut fresh = TcpStream::connect(target).await.unwrap();
            fresh.write_all(b"again").await.unwrap();
            fresh.read_exact(&mut greeting).await.unwrap();
            assert_eq!(&greeting, b"again");
        })
        .await
        .expect("TCP and UDP did not recover on their original port");
    }
    drop(connection);
    stop_client.cancel();
    timeout(Duration::from_secs(10), client_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    stop_server.cancel();
    timeout(Duration::from_secs(10), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server_node.close().await;
    echo_task.abort();
    udp_echo_task.abort();
}
