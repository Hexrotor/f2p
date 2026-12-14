//! A direct QUIC connection riding a punched UDP socket.
//!
//! The TLS certificate is self-signed but deterministic: both peers derive it
//! from the 16-byte session token, and the client pins the exact certificate
//! before sending the token in the first stream. An on-path attacker who does
//! not know the token cannot present a matching certificate.

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use quinn::{
    Connection, Endpoint, EndpointConfig, SendStream, TransportConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    },
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UdpSocket,
};

use crate::error::{Error, Result};

pub const ALPN: &[u8] = b"f2p-direct/0.3.0";
/// A syntactically valid DNS name for SNI and the certificate SAN. The
/// certificate is compared byte for byte, so the name is not trusted.
const SERVER_NAME: &str = "f2p-direct-v3";
pub const TOKEN_LEN: usize = 16;
pub const STREAM_CONTROL: u8 = 0x01;
pub const STREAM_DATA: u8 = 0x02;
pub const STREAM_DATA_ZSTD: u8 = 0x03;

/// A fresh bearer token for one punch and its bound TLS certificate.
pub fn session_token() -> [u8; TOKEN_LEN] {
    rand::random()
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(3);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

fn quinn<E: std::fmt::Display>(error: E) -> Error {
    Error::Quinn(error.to_string())
}

/// A QUIC endpoint bound to a punched UDP socket. The endpoint must stay alive
/// for the lifetime of every connection it produced.
pub struct DirectEndpoint {
    endpoint: Endpoint,
}

impl DirectEndpoint {
    /// Builds the server endpoint for one session. The self-signed
    /// certificate is derived from the session token, so the client can pin
    /// the exact certificate before sending the token or any payload.
    pub fn listen(socket: UdpSocket, token: [u8; TOKEN_LEN]) -> Result<Self> {
        let server = server_config(&token)?;
        let runtime = quinn::default_runtime()
            .ok_or_else(|| Error::Direct("no async runtime available".into()))?;
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(server),
            socket.into_std()?,
            runtime,
        )
        .map_err(quinn)?;
        Ok(Self { endpoint })
    }

    pub fn dial(socket: UdpSocket) -> Result<Self> {
        let runtime = quinn::default_runtime()
            .ok_or_else(|| Error::Direct("no async runtime available".into()))?;
        let endpoint = Endpoint::new(EndpointConfig::default(), None, socket.into_std()?, runtime)
            .map_err(quinn)?;
        Ok(Self { endpoint })
    }

    pub async fn accept(&self, token: [u8; TOKEN_LEN]) -> Result<Connection> {
        let deadline = tokio::time::Instant::now() + ACCEPT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Error::Timeout("QUIC handshake"));
            }
            let incoming = match tokio::time::timeout(remaining, self.endpoint.accept()).await {
                Ok(Some(incoming)) => incoming,
                Ok(None) => return Err(Error::Direct("endpoint closed".into())),
                Err(_) => return Err(Error::Timeout("QUIC handshake")),
            };
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let connection =
                match tokio::time::timeout(remaining.min(CANDIDATE_TIMEOUT), incoming).await {
                    Ok(Ok(connection)) => connection,
                    Ok(Err(error)) => {
                        // Address scanning can reach this socket; a failed
                        // candidate must not consume the whole accept window.
                        tracing::debug!(%error, "direct QUIC handshake rejected");
                        continue;
                    }
                    Err(_) => continue,
                };
            let auth_timeout = remaining.min(CANDIDATE_TIMEOUT);
            let authenticated = tokio::time::timeout_at(
                deadline,
                Self::authenticate(&connection, token, auth_timeout),
            )
            .await;
            match authenticated {
                Ok(Ok(())) => return Ok(connection),
                Ok(Err(error)) => {
                    tracing::debug!(%error, "direct QUIC authentication rejected");
                    connection.close(1u32.into(), b"authentication failed");
                    continue;
                }
                Err(_) => return Err(Error::Timeout("QUIC handshake")),
            }
        }
    }

    async fn authenticate(
        connection: &Connection,
        token: [u8; TOKEN_LEN],
        timeout: Duration,
    ) -> Result<()> {
        let (mut send, mut receive) = tokio::time::timeout(timeout, connection.accept_bi())
            .await
            .map_err(|_| Error::Timeout("QUIC authentication stream"))?
            .map_err(quinn)?;
        let mut received = [0u8; TOKEN_LEN];
        tokio::time::timeout(timeout, receive.read_exact(&mut received))
            .await
            .map_err(|_| Error::Timeout("QUIC authentication token"))?
            .map_err(quinn)?;
        if !bool::from(received.ct_eq(&token)) {
            return Err(Error::Direct("session token mismatch".into()));
        }
        tokio::time::timeout(timeout, send.write_all(&[1]))
            .await
            .map_err(|_| Error::Timeout("QUIC authentication response"))?
            .map_err(quinn)?;
        send.finish().map_err(quinn)?;
        Ok(())
    }

    pub async fn connect(&self, remote: SocketAddr, token: [u8; TOKEN_LEN]) -> Result<Connection> {
        let client = client_config(&token)?;
        let connection = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            self.endpoint
                .connect_with(client, remote, SERVER_NAME)
                .map_err(quinn)?,
        )
        .await
        .map_err(|_| Error::Timeout("QUIC handshake"))?
        .map_err(quinn)?;

        let (mut send, mut receive) = tokio::time::timeout(AUTH_TIMEOUT, connection.open_bi())
            .await
            .map_err(|_| Error::Timeout("QUIC authentication stream"))?
            .map_err(quinn)?;
        tokio::time::timeout(AUTH_TIMEOUT, send.write_all(&token))
            .await
            .map_err(|_| Error::Timeout("QUIC authentication token"))?
            .map_err(quinn)?;
        send.finish().map_err(quinn)?;
        let mut response = [0u8; 1];
        tokio::time::timeout(AUTH_TIMEOUT, receive.read_exact(&mut response))
            .await
            .map_err(|_| Error::Timeout("QUIC authentication response"))?
            .map_err(quinn)?;
        if response[0] != 1 {
            connection.close(1u32.into(), b"bad token");
            return Err(Error::Direct("server rejected the session token".into()));
        }
        Ok(connection)
    }
}

/// A bidirectional QUIC stream with its stream-type byte already consumed.
pub struct QuicStream {
    send: SendStream,
    receive: quinn::RecvStream,
}

impl AsyncRead for QuicStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().receive).poll_read(cx, buf)
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
            .map_err(io::Error::other)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
    }
}

/// Opens a stream and writes its type byte.
pub async fn open_stream(connection: &Connection, kind: u8) -> Result<QuicStream> {
    let (mut send, receive) = connection.open_bi().await.map_err(quinn)?;
    send.write_all(&[kind]).await.map_err(quinn)?;
    Ok(QuicStream { send, receive })
}

/// Accepts a stream and returns its type byte with the payload stream.
pub async fn accept_stream(connection: &Connection) -> Result<(u8, QuicStream)> {
    let (send, mut receive) = connection.accept_bi().await.map_err(quinn)?;
    let mut kind = [0u8; 1];
    tokio::time::timeout(AUTH_TIMEOUT, receive.read_exact(&mut kind))
        .await
        .map_err(|_| Error::Timeout("QUIC stream type"))?
        .map_err(quinn)?;
    Ok((kind[0], QuicStream { send, receive }))
}

fn transport() -> TransportConfig {
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(
        Duration::from_secs(60).try_into().expect("60 seconds fits"),
    ));
    transport.keep_alive_interval(Some(Duration::from_secs(15)));
    // This transport carries a small fixed control stream and at most one
    // data stream per forwarded connection; QUIC defaults would let a token
    // holder buffer hundreds of megabytes in unused uni streams.
    transport.max_concurrent_uni_streams(0u32.into());
    transport.max_concurrent_bidi_streams(64u32.into());
    transport.stream_receive_window(1_250_000u32.into());
    transport.receive_window(15_000_000u32.into());
    transport.datagram_receive_buffer_size(None);
    transport
}

/// The libp2p TLS stack already selects aws-lc-rs; using the same provider
/// here avoids linking a second crypto backend.
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Derives one deterministic self-signed certificate from the 128-bit session
/// token. Both peers build the same certificate, so the client can compare the
/// certificate it receives byte for byte before sending the token. An attacker
/// that cannot guess the token cannot present a matching certificate.
fn certificate_for(
    token: &[u8; TOKEN_LEN],
) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    // PKCS#8 v1 wrapper for a raw Ed25519 seed (RFC 8410).
    const PKCS8_ED25519_PREFIX: [u8; 16] = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let seed = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, token);
    let mut pkcs8 = [0u8; 48];
    pkcs8[..16].copy_from_slice(&PKCS8_ED25519_PREFIX);
    pkcs8[16..].copy_from_slice(seed.as_ref());

    let key = PrivatePkcs8KeyDer::from(pkcs8.to_vec());
    let key_pair = rcgen::KeyPair::from_der_and_sign_algo(
        &PrivateKeyDer::Pkcs8(key.clone_key()),
        &rcgen::PKCS_ED25519,
    )
    .map_err(|error| Error::Direct(format!("key derivation failed: {error}")))?;
    let params = rcgen::CertificateParams::new(vec![SERVER_NAME.to_string()])
        .map_err(|error| Error::Direct(format!("certificate generation failed: {error}")))?;
    let certificate = params
        .self_signed(&key_pair)
        .map_err(|error| Error::Direct(format!("certificate generation failed: {error}")))?;

    Ok((
        CertificateDer::from(certificate.der().to_vec()),
        PrivateKeyDer::Pkcs8(key),
    ))
}

fn server_config(token: &[u8; TOKEN_LEN]) -> Result<quinn::ServerConfig> {
    let (certificate, key) = certificate_for(token)?;

    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(crypto_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Direct(format!("TLS configuration failed: {error}")))?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .map_err(|error| Error::Direct(format!("TLS configuration failed: {error}")))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let crypto = QuicServerConfig::try_from(tls)
        .map_err(|error| Error::Direct(format!("QUIC TLS configuration failed: {error}")))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport()));
    Ok(config)
}

fn client_config(token: &[u8; TOKEN_LEN]) -> Result<quinn::ClientConfig> {
    let provider = crypto_provider();
    let (certificate, _) = certificate_for(token)?;
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider.clone()))
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Direct(format!("TLS configuration failed: {error}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertificate {
            expected: certificate.as_ref().to_vec(),
            provider,
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let crypto = QuicClientConfig::try_from(tls)
        .map_err(|error| Error::Direct(format!("QUIC TLS configuration failed: {error}")))?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(Arc::new(transport()));
    Ok(config)
}

#[derive(Debug)]
struct PinnedCertificate {
    expected: Vec<u8>,
    provider: rustls::crypto::CryptoProvider,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.expected.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "direct peer certificate does not match the session token".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_authentication_and_stream_round_trip() {
        let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_socket.local_addr().unwrap();
        let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let token = session_token();
        let server = DirectEndpoint::listen(server_socket, token).unwrap();
        let client = DirectEndpoint::dial(client_socket).unwrap();

        let accept = async { server.accept(token).await.unwrap() };
        let connect = async { client.connect(server_addr, token).await.unwrap() };
        let (server_connection, client_connection) = tokio::join!(accept, connect);

        let client_stream = open_stream(&client_connection, STREAM_CONTROL)
            .await
            .unwrap();
        let (kind, mut server_stream) = accept_stream(&server_connection).await.unwrap();
        assert_eq!(kind, STREAM_CONTROL);

        let mut client_stream = client_stream;
        client_stream.write_all(b"ping").await.unwrap();
        client_stream.shutdown().await.unwrap();
        let mut buffer = [0u8; 4];
        server_stream.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"ping");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wrong_token_is_rejected() {
        let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_socket.local_addr().unwrap();
        let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let server = DirectEndpoint::listen(server_socket, [1u8; TOKEN_LEN]).unwrap();
        let client = DirectEndpoint::dial(client_socket).unwrap();

        let accept = async { server.accept([1u8; TOKEN_LEN]).await };
        let connect = async { client.connect(server_addr, [2u8; TOKEN_LEN]).await };
        let (server_result, client_result) = tokio::join!(accept, connect);
        assert!(server_result.is_err());
        assert!(client_result.is_err());
    }
}
