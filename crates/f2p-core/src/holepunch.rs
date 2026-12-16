//! Signaling exchange and NAT detection shared by both roles.

use std::time::Duration;

use f2p_config::Config;
use f2p_proto::signal::{
    MSG2_LEN, MSG3_LEN, NatEndpoint, NatInfoMessage, NatType, PortWindow, PunchReady, ServerReply,
};
use f2p_punch::{
    BOTH_EASY_SOCKETS, DEFAULT_STUN_SERVERS, MappedAddr, NatInfo, SocketArray, create_punch_socket,
    nat::detect,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UdpSocket,
};

use crate::error::{Error, Result};

pub const SIGNAL_TIMEOUT: Duration = Duration::from_secs(30);
pub const SIGNAL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
pub const CLIENT_INFO_TIMEOUT: Duration = Duration::from_secs(5);
pub const STUN_TIMEOUT: Duration = Duration::from_secs(3);
const STUN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);
const STUN_CALL_BUDGET: Duration = Duration::from_secs(6);

pub fn stun_servers(config: &Config) -> Vec<String> {
    if config.common.stun_servers.is_empty() {
        DEFAULT_STUN_SERVERS
            .iter()
            .map(|server| (*server).to_string())
            .collect()
    } else {
        config.common.stun_servers.clone()
    }
}

pub async fn detect_nat(config: &Config) -> Result<NatInfo> {
    detect(&stun_servers(config), STUN_TIMEOUT)
        .await
        .map_err(Error::Punch)
}

/// Tries the configured STUN servers in order for a fresh mapping within a
/// bounded overall budget.
pub async fn create_socket(servers: &[String]) -> Result<(UdpSocket, MappedAddr)> {
    let deadline = tokio::time::Instant::now() + STUN_CALL_BUDGET;
    let mut last = None;
    for server in servers {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let timeout = STUN_ATTEMPT_TIMEOUT.min(remaining);
        match create_punch_socket(server, timeout).await {
            Ok(value) => return Ok(value),
            Err(error) => last = Some(error),
        }
    }
    Err(match last {
        Some(error) => Error::Punch(error),
        None => Error::Protocol("no STUN server configured".into()),
    })
}

/// Tries the configured STUN servers in order for an easy-symmetric array
/// within a bounded overall budget. Returns the public IPv4 address observed
/// by the array probes, which must match across all probes.
pub async fn create_array(
    servers: &[String],
    incremental: bool,
) -> Result<(SocketArray, PortWindow, std::net::Ipv4Addr)> {
    let deadline = tokio::time::Instant::now() + STUN_CALL_BUDGET;
    let mut last = None;
    for server in servers {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        // create_with_base bounds resolution and its three probes together.
        let timeout = STUN_TIMEOUT.min(remaining);
        match SocketArray::create_with_base(BOTH_EASY_SOCKETS, server, timeout, incremental).await {
            Ok(value) => return Ok(value),
            Err(error) => last = Some(error),
        }
    }
    Err(match last {
        Some(error) => Error::Punch(error),
        None => Error::Protocol("no STUN server configured".into()),
    })
}

/// Runs the initiator half of the signaling exchange.
pub async fn client_exchange<S>(
    stream: &mut S,
    my_nat: NatInfo,
    window: PortWindow,
    transaction: u32,
) -> Result<(ServerReply, PunchReady)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = NatInfoMessage {
        endpoint: NatEndpoint {
            nat_type: my_nat.nat_type,
            public_ip: my_nat.public_ip,
            public_port: my_nat.public_port,
        },
        window,
        tid: transaction,
    };
    write_signal(stream, &request.encode(), "signaling request").await?;
    tracing::info!(
        nat = ?my_nat.nat_type,
        public = %format!("{}:{}", my_nat.public_ip, my_nat.public_port),
        window = ?window,
        "Sent NAT info to server"
    );

    let mut reply_bytes = [0u8; MSG2_LEN];
    tokio::time::timeout(SIGNAL_TIMEOUT, stream.read_exact(&mut reply_bytes))
        .await
        .map_err(|_| Error::Timeout("signaling reply"))??;
    let reply = ServerReply::decode(&reply_bytes)?;
    if reply.error {
        return Err(Error::Protocol("server rejected the punch request".into()));
    }
    tracing::info!(
        nat = ?reply.endpoint.nat_type,
        public = %format!("{}:{}", reply.endpoint.public_ip, reply.endpoint.public_port),
        method = ?reply.method,
        window = ?reply.window,
        "Received server NAT info"
    );

    let mut ready_bytes = [0u8; MSG3_LEN];
    tokio::time::timeout(SIGNAL_TIMEOUT, stream.read_exact(&mut ready_bytes))
        .await
        .map_err(|_| Error::Timeout("punch ready"))??;
    let ready = PunchReady::decode(&ready_bytes)?;
    if ready.error {
        return Err(Error::Protocol(format!(
            "server could not start the punch (code {})",
            ready.code
        )));
    }
    Ok((reply, ready))
}

pub async fn read_client_info<S>(stream: &mut S) -> Result<NatInfoMessage>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut bytes = [0u8; f2p_proto::signal::MSG1_LEN];
    tokio::time::timeout(CLIENT_INFO_TIMEOUT, stream.read_exact(&mut bytes))
        .await
        .map_err(|_| Error::Timeout("client signaling"))??;
    Ok(NatInfoMessage::decode(&bytes)?)
}

/// Reads the one-byte NAT type returned by the pre-query handler.
pub async fn client_query_nat<S>(stream: &mut S) -> Result<NatType>
where
    S: AsyncRead + Unpin,
{
    let mut reply = [0u8; 1];
    tokio::time::timeout(CLIENT_INFO_TIMEOUT, stream.read_exact(&mut reply))
        .await
        .map_err(|_| Error::Timeout("NAT query reply"))??;
    NatType::from_byte(reply[0]).ok_or_else(|| Error::Protocol("invalid NAT type".into()))
}

/// Answers a NAT pre-query with the server's current NAT type.
pub async fn server_send_nat<S>(stream: &mut S, nat: NatType) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    write_signal(stream, &[nat as u8], "NAT query reply").await
}

pub async fn send_server_reply<S>(stream: &mut S, reply: &ServerReply) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_signal(stream, &reply.encode(), "signaling reply").await
}

pub async fn send_ready<S>(stream: &mut S, ready: &PunchReady) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_signal(stream, &ready.encode(), "punch ready").await
}

async fn write_signal<S>(stream: &mut S, bytes: &[u8], what: &'static str) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    tokio::time::timeout(SIGNAL_WRITE_TIMEOUT, stream.write_all(bytes))
        .await
        .map_err(|_| Error::Timeout(what))??;
    Ok(())
}

/// Re-exported so the roles do not each import the same conversion.
pub fn nat_info(nat_type: f2p_proto::signal::NatType, mapped: f2p_punch::MappedAddr) -> NatInfo {
    NatInfo {
        nat_type,
        public_ip: mapped.ip,
        public_port: mapped.port,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2p_proto::signal::NatType;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn signaling_round_trip_on_a_duplex_stream() {
        let (mut client, mut server) = tokio::io::duplex(256);
        let my_nat = NatInfo {
            nat_type: NatType::Cone,
            public_ip: Ipv4Addr::new(203, 0, 113, 1),
            public_port: 4000,
        };
        let server_nat = NatInfo {
            nat_type: NatType::SymmetricEasyInc,
            public_ip: Ipv4Addr::new(203, 0, 113, 2),
            public_port: 5000,
        };

        let client_task = client_exchange(
            &mut client,
            my_nat,
            PortWindow {
                base: 6000,
                count: 25,
            },
            9,
        );
        let server_task = async {
            let info = read_client_info(&mut server).await.unwrap();
            assert_eq!(info.tid, 9);
            assert_eq!(info.window.count, 25);
            send_server_reply(
                &mut server,
                &ServerReply {
                    endpoint: NatEndpoint {
                        nat_type: server_nat.nat_type,
                        public_ip: server_nat.public_ip,
                        public_port: server_nat.public_port,
                    },
                    window: PortWindow::NONE,
                    method: f2p_proto::signal::PunchMethod::SymToCone,
                    token: [7u8; 16],
                    error: false,
                },
            )
            .await
            .unwrap();
            send_ready(
                &mut server,
                &PunchReady {
                    error: false,
                    code: 0,
                },
            )
            .await
            .unwrap();
        };
        let (client_result, ()) = tokio::join!(client_task, server_task);
        let (reply, ready) = client_result.unwrap();
        assert_eq!(reply.token, [7u8; 16]);
        assert_eq!(reply.method, f2p_proto::signal::PunchMethod::SymToCone);
        assert!(!ready.error);
    }

    #[tokio::test]
    async fn nat_query_round_trip_on_a_duplex_stream() {
        let (mut client, mut server) = tokio::io::duplex(8);
        let server_task = async {
            server_send_nat(&mut server, NatType::SymmetricHard)
                .await
                .unwrap();
        };
        let (nat, ()) = tokio::join!(client_query_nat(&mut client), server_task);
        assert_eq!(nat.unwrap(), NatType::SymmetricHard);
    }

    #[test]
    fn stun_server_defaults_are_used_when_empty() {
        let config = Config::default();
        let expected: Vec<String> = DEFAULT_STUN_SERVERS
            .iter()
            .map(|server| (*server).to_string())
            .collect();
        assert_eq!(stun_servers(&config), expected);
    }
}
