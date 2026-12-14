//! Control-stream heartbeats and the server-side control loop.

use std::{collections::HashMap, time::Duration};

use f2p_proto::{DEFAULT_TTL_MS, ErrorCode, MessageType, UnifiedMessage};
use tokio::time::{Instant, interval, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    control::ControlStream,
    error::{Error, Result, sanitized},
    services::{ServiceDecision, ServiceRegistry, service_response},
};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
pub const CLIENT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_MISSED_ACKS: u8 = 2;
const SHUTDOWN_NOTIFY_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_DRAIN: Duration = Duration::from_millis(100);
const SERVICE_FAILURE_BASE: Duration = Duration::from_millis(250);
const SERVICE_FAILURE_MAX: Duration = Duration::from_secs(1);

fn heartbeat(text: &str) -> UnifiedMessage {
    UnifiedMessage {
        r#type: MessageType::Heartbeat as i32,
        message: text.into(),
        ttl_ms: DEFAULT_TTL_MS,
        ..UnifiedMessage::default()
    }
}

fn shutdown(message_type: MessageType, text: &str) -> UnifiedMessage {
    UnifiedMessage {
        r#type: message_type as i32,
        message: text.into(),
        ttl_ms: DEFAULT_TTL_MS,
        ..UnifiedMessage::default()
    }
}

/// Runs the server's side of an authenticated control stream.
pub async fn run_server(
    control: &mut ControlStream,
    registry: &ServiceRegistry,
    cancel: &CancellationToken,
    client: &str,
) -> Result<()> {
    let mut ticker = interval(HEARTBEAT_INTERVAL);
    ticker.tick().await; // the first tick fires immediately
    let mut waiting_ack = false;
    let mut missed = 0u8;
    let mut service_failures: HashMap<String, u32> = HashMap::new();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!(client = %client, "Notifying client of server shutdown");
                let _ = tokio::time::timeout(SHUTDOWN_NOTIFY_TIMEOUT, async {
                    if control
                        .send(&shutdown(MessageType::ServerShutdown, "server shutting down"))
                        .await
                        .is_ok()
                    {
                        let _ = control.shutdown().await;
                    }
                })
                .await;
                sleep(SHUTDOWN_DRAIN).await;
                return Ok(());
            }
            _ = ticker.tick() => {
                if waiting_ack {
                    missed += 1;
                    tracing::warn!(client = %client, missed, "Heartbeat ack timeout");
                    if missed >= MAX_MISSED_ACKS {
                        tracing::warn!(
                            client = %client,
                            "Too many missed heartbeat acks, closing session"
                        );
                        return Err(Error::HeartbeatTimeout);
                    }
                }
                if let Err(error) = control.send(&heartbeat("ping")).await {
                    tracing::error!(client = %client, %error, "Failed to send heartbeat");
                    return Err(error);
                }
                waiting_ack = true;
            }
            message = control.recv() => {
                let message = message?;
                match message.message_type() {
                    Some(MessageType::Heartbeat) => {
                        if waiting_ack && message.message == "pong" {
                            waiting_ack = false;
                            missed = 0;
                        }
                    }
                    Some(MessageType::ServiceRequest) => {
                        let service = sanitized(&message.service_name);
                        let protocol = sanitized(&message.protocol);
                        tracing::info!(
                            client = %client,
                            service = %service,
                            protocol = %protocol,
                            "Service verification request received"
                        );
                        let decision = registry.validate(&message);
                        if let ServiceDecision::Rejected { code, message: reason } = &decision {
                            tracing::warn!(
                                client = %client,
                                service = %service,
                                protocol = %protocol,
                                code = ?code,
                                reason = %sanitized(reason),
                                "Service verification failed"
                            );
                        }
                        match &decision {
                            ServiceDecision::Rejected {
                                code: ErrorCode::InvalidPassword,
                                ..
                            } => {
                                let count = service_failures
                                    .entry(message.service_name.clone())
                                    .or_insert(0);
                                *count = count.saturating_add(1);
                                let delay = SERVICE_FAILURE_BASE
                                    .saturating_mul(1 << (*count).min(4))
                                    .min(SERVICE_FAILURE_MAX);
                                sleep(delay).await;
                            }
                            ServiceDecision::Ready { .. } => {
                                service_failures.remove(&message.service_name);
                            }
                            ServiceDecision::Rejected { .. } => {}
                        }
                        let response = service_response(&message, &decision);
                        control.send(&response).await?;
                    }
                    Some(MessageType::ClientShutdown) => {
                        tracing::info!(
                            client = %client,
                            "Received shutdown notification from client"
                        );
                        return Ok(());
                    }
                    _ => {
                        tracing::debug!(
                            client = %client,
                            message_type = ?message.message_type(),
                            "Received control message"
                        );
                    }
                }
            }
        }
    }
}

/// Runs the client's side of an authenticated control stream. Any server
/// silence beyond the deadline is treated as a dead session.
pub async fn run_client(
    control: &mut ControlStream,
    cancel: &CancellationToken,
    server: &str,
) -> Result<()> {
    let mut deadline = Instant::now() + CLIENT_HEARTBEAT_TIMEOUT;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = tokio::time::timeout(SHUTDOWN_NOTIFY_TIMEOUT, async {
                    if control
                        .send(&shutdown(MessageType::ClientShutdown, "client shutting down"))
                        .await
                        .is_ok()
                    {
                        let _ = control.shutdown().await;
                    }
                })
                .await;
                sleep(SHUTDOWN_DRAIN).await;
                return Ok(());
            }
            _ = sleep_until(deadline) => {
                tracing::warn!(server = %server, "Heartbeat timeout, closing control stream to reconnect");
                return Err(Error::HeartbeatTimeout);
            }
            message = control.recv() => {
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::error!(server = %server, %error, "Control stream dispatcher error");
                        return Err(error);
                    }
                };
                match message.message_type() {
                    Some(MessageType::Heartbeat) => {
                        deadline = Instant::now() + CLIENT_HEARTBEAT_TIMEOUT;
                        if message.message == "ping"
                            && let Err(error) = control.send(&heartbeat("pong")).await
                        {
                            tracing::error!(server = %server, %error, "Failed to send heartbeat ack");
                            return Err(error);
                        }
                    }
                    Some(MessageType::ServerShutdown) => {
                        return Err(Error::ServerShutdown(sanitized(&message.message)));
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ControlStream;
    use f2p_config::ServerConfig;
    use f2p_proto::ErrorCode;

    #[tokio::test]
    async fn the_client_answers_a_ping_with_a_pong() {
        let (a, b) = tokio::io::duplex(2048);
        let mut server = ControlStream::new(a);
        let mut client = ControlStream::new(b);
        let cancel = CancellationToken::new();
        let client_task = run_client(&mut client, &cancel, "test");
        let server_task = async {
            server.send(&heartbeat("ping")).await.unwrap();
            let pong = server.recv().await.unwrap();
            assert_eq!(pong.message_type(), Some(MessageType::Heartbeat));
            assert_eq!(pong.message, "pong");
            cancel.cancel();
        };
        let (client_result, ()) = tokio::join!(client_task, server_task);
        assert!(client_result.is_ok());
    }

    #[tokio::test]
    async fn the_server_answers_a_service_request() {
        let (a, b) = tokio::io::duplex(2048);
        let mut server = ControlStream::new(a);
        let mut client = ControlStream::new(b);
        let registry = ServiceRegistry::from_server(&ServerConfig {
            compress: true,
            services: vec![f2p_config::ServiceConfig {
                name: "ssh".into(),
                target: "127.0.0.1:22".into(),
                protocol: vec!["tcp".into()],
                enabled: true,
                ..f2p_config::ServiceConfig::default()
            }],
            ..ServerConfig::default()
        });
        let cancel = CancellationToken::new();
        let server_task = run_server(&mut server, &registry, &cancel, "test");
        let client_task = async {
            client
                .send(&UnifiedMessage {
                    r#type: MessageType::ServiceRequest as i32,
                    service_name: "ssh".into(),
                    protocol: "tcp".into(),
                    ttl_ms: DEFAULT_TTL_MS,
                    ..UnifiedMessage::default()
                })
                .await
                .unwrap();
            let response = client.recv().await.unwrap();
            assert_eq!(response.message_type(), Some(MessageType::ServiceResponse));
            assert!(response.success);
            assert_eq!(response.error_kind(), Some(ErrorCode::NoError));
            cancel.cancel();
        };
        let (server_result, ()) = tokio::join!(server_task, client_task);
        assert!(server_result.is_ok());
    }
}
