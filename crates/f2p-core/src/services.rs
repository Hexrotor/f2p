//! Server-side service registry and the client-side verification exchange.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use f2p_config::{LocalServiceConfig, ServerConfig, ServiceConfig};
use f2p_proto::{DEFAULT_TTL_MS, ErrorCode, MessageType, UnifiedMessage};
use subtle::ConstantTimeEq;

use crate::{
    control::ControlStream,
    error::{Error, Result, sanitized},
};

pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
struct ServiceEntry {
    config: ServiceConfig,
    protocols: HashSet<String>,
}

/// The services a server exports, indexed by name.
#[derive(Clone, Debug)]
pub struct ServiceRegistry {
    entries: HashMap<String, ServiceEntry>,
    default_compress: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceDecision {
    Ready { compress: bool, target: String },
    Rejected { code: ErrorCode, message: String },
}

impl ServiceRegistry {
    pub fn from_server(server: &ServerConfig) -> Self {
        let mut entries = HashMap::new();
        for service in &server.services {
            let protocols = service.protocol.iter().cloned().collect();
            entries.insert(
                service.name.clone(),
                ServiceEntry {
                    config: service.clone(),
                    protocols,
                },
            );
        }
        Self {
            entries,
            default_compress: server.compress,
        }
    }

    /// Applies the same checks, in the same order, as the service handshake:
    /// existence, enabled flag, protocol support, then the optional service
    /// password.
    pub fn validate(&self, request: &UnifiedMessage) -> ServiceDecision {
        if request.service_name.is_empty() || request.protocol.is_empty() {
            return ServiceDecision::Rejected {
                code: ErrorCode::NoError,
                message: "invalid service request format".into(),
            };
        }
        let Some(entry) = self.entries.get(&request.service_name) else {
            return ServiceDecision::Rejected {
                code: ErrorCode::ServiceNotFound,
                message: format!("service '{}' not found on server", request.service_name),
            };
        };
        if !entry.config.enabled {
            return ServiceDecision::Rejected {
                code: ErrorCode::ServiceDisabled,
                message: format!("service '{}' is disabled", request.service_name),
            };
        }
        if !entry.protocols.contains(&request.protocol) {
            return ServiceDecision::Rejected {
                code: ErrorCode::ProtocolNotSupported,
                message: format!(
                    "protocol '{}' is not supported for service '{}'",
                    request.protocol, request.service_name
                ),
            };
        }
        if !entry.config.password.is_empty() {
            if request.service_password.is_empty() {
                return ServiceDecision::Rejected {
                    code: ErrorCode::PasswordRequiredError,
                    message: format!("password required for service '{}'", request.service_name),
                };
            }
            if !bool::from(
                request
                    .service_password
                    .as_bytes()
                    .ct_eq(entry.config.password.as_str().as_bytes()),
            ) {
                return ServiceDecision::Rejected {
                    code: ErrorCode::InvalidPassword,
                    message: format!("invalid password for service '{}'", request.service_name),
                };
            }
        }
        ServiceDecision::Ready {
            compress: entry.config.compress.unwrap_or(self.default_compress),
            target: entry.config.target.clone(),
        }
    }
}

/// Builds the response for a request, including the compression flag the
/// client caches for later data streams.
pub fn service_response(request: &UnifiedMessage, decision: &ServiceDecision) -> UnifiedMessage {
    let mut response = UnifiedMessage {
        r#type: MessageType::ServiceResponse as i32,
        ttl_ms: DEFAULT_TTL_MS,
        ..UnifiedMessage::default()
    };
    match decision {
        ServiceDecision::Ready { compress, .. } => {
            response.success = true;
            response.message = format!(
                "service '{}' ready with protocol '{}'",
                request.service_name, request.protocol
            );
            response.data.insert("zstd".into(), compress.to_string());
        }
        ServiceDecision::Rejected { code, message } => {
            response.success = false;
            response.error_code = *code as i32;
            response.message = message.clone();
        }
    }
    response
}

/// Verifies every enabled local service/protocol and returns whether the
/// server will compress that pair's data streams.
pub async fn verify_services(
    control: &mut ControlStream,
    services: &[LocalServiceConfig],
) -> Result<HashMap<(String, String), bool>> {
    let mut compression = HashMap::new();
    let mut verified = 0usize;
    tracing::info!("Verifying service configuration");
    for service in services {
        if !service.enabled {
            tracing::debug!(service = %sanitized(&service.name), "Skipping disabled service");
            continue;
        }
        let service_name = sanitized(&service.name);
        for protocol in &service.protocol {
            let protocol_label = sanitized(protocol);
            tracing::debug!(service = %service_name, protocol = %protocol_label, "Verifying service");
            let request = UnifiedMessage {
                r#type: MessageType::ServiceRequest as i32,
                ttl_ms: DEFAULT_TTL_MS,
                service_name: service.name.clone(),
                protocol: protocol.clone(),
                service_password: service.password.as_str().to_owned(),
                ..UnifiedMessage::default()
            };
            control.send(&request).await?;
            let response = wait_for_service_response(control, VERIFY_TIMEOUT).await?;
            if response.message_type() != Some(MessageType::ServiceResponse) {
                return Err(Error::Protocol(format!(
                    "expected a service response, got {:?}",
                    response.message_type()
                )));
            }
            if !response.success {
                let code = response.error_kind().unwrap_or(ErrorCode::NoError);
                let error = Error::Service {
                    code,
                    message: describe_failure(&request, code, &response.message),
                };
                tracing::error!(
                    service = %service_name,
                    protocol = %protocol_label,
                    %error,
                    "Service verification failed"
                );
                return Err(error);
            }
            let compress = response
                .data
                .get("zstd")
                .map(|value| value.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            tracing::info!(
                service = %service_name,
                protocol = %protocol_label,
                "Service verified successfully"
            );
            compression.insert((service.name.clone(), protocol.clone()), compress);
            tracing::debug!(
                service = %service_name,
                protocol = %protocol_label,
                zstd = compress,
                "Cached service compression decision"
            );
            verified += 1;
        }
    }
    if verified > 0 {
        tracing::info!("All services verified successfully");
    }
    Ok(compression)
}

fn describe_failure(request: &UnifiedMessage, code: ErrorCode, server_message: &str) -> String {
    match code {
        ErrorCode::ServiceNotFound => {
            format!("service '{}' not found on server", request.service_name)
        }
        ErrorCode::ProtocolNotSupported => format!(
            "protocol '{}' is not supported for service '{}'",
            request.protocol, request.service_name
        ),
        ErrorCode::ServiceDisabled => {
            format!("service '{}' is disabled on server", request.service_name)
        }
        ErrorCode::PasswordRequiredError => {
            format!("password required for service '{}'", request.service_name)
        }
        ErrorCode::InvalidPassword => {
            format!("invalid password for service '{}'", request.service_name)
        }
        _ if server_message.is_empty() => "service verification failed".into(),
        _ => sanitized(server_message),
    }
}

/// Waits for a service response while keeping the control session's heartbeat
/// alive. The server may legitimately send a ping during verification.
async fn wait_for_service_response(
    control: &mut ControlStream,
    limit: Duration,
) -> Result<UnifiedMessage> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Error::Timeout("service response"));
        }
        let message = control
            .recv_timeout(remaining)
            .await?
            .ok_or(Error::Timeout("service response"))?;
        match message.message_type() {
            Some(MessageType::ServiceResponse) => return Ok(message),
            Some(MessageType::Heartbeat) if message.message == "ping" => {
                let mut pong = UnifiedMessage::with_type(MessageType::Heartbeat);
                pong.message = "pong".into();
                pong.ttl_ms = DEFAULT_TTL_MS;
                control.send(&pong).await?;
            }
            Some(MessageType::Heartbeat) => {}
            Some(MessageType::ServerShutdown) => {
                return Err(Error::ServerShutdown(sanitized(&message.message)));
            }
            other => {
                return Err(Error::Protocol(format!(
                    "expected a service response, got {other:?}"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_config() -> ServerConfig {
        ServerConfig {
            password_hash: String::new(),
            compress: true,
            services: vec![
                ServiceConfig {
                    name: "ssh".into(),
                    target: "127.0.0.1:22".into(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into()],
                    enabled: true,
                    compress: None,
                },
                ServiceConfig {
                    name: "dns".into(),
                    target: "127.0.0.1:53".into(),
                    password: "pin".into(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["udp".into()],
                    enabled: true,
                    compress: Some(false),
                },
                ServiceConfig {
                    name: "off".into(),
                    target: "127.0.0.1:9".into(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into()],
                    enabled: false,
                    compress: None,
                },
            ],
        }
    }

    fn request(name: &str, protocol: &str, password: &str) -> UnifiedMessage {
        UnifiedMessage {
            r#type: MessageType::ServiceRequest as i32,
            service_name: name.into(),
            protocol: protocol.into(),
            service_password: password.into(),
            ..UnifiedMessage::default()
        }
    }

    #[test]
    fn accepts_a_known_service_and_inherits_compression() {
        let registry = ServiceRegistry::from_server(&server_config());
        assert_eq!(
            registry.validate(&request("ssh", "tcp", "")),
            ServiceDecision::Ready {
                compress: true,
                target: "127.0.0.1:22".into()
            }
        );
    }

    #[test]
    fn a_service_override_wins_over_the_server_default() {
        let registry = ServiceRegistry::from_server(&server_config());
        assert_eq!(
            registry.validate(&request("dns", "udp", "pin")),
            ServiceDecision::Ready {
                compress: false,
                target: "127.0.0.1:53".into()
            }
        );
    }

    #[test]
    fn rejects_missing_disabled_and_unsupported_services() {
        let registry = ServiceRegistry::from_server(&server_config());
        assert!(matches!(
            registry.validate(&request("missing", "tcp", "")),
            ServiceDecision::Rejected {
                code: ErrorCode::ServiceNotFound,
                ..
            }
        ));
        assert!(matches!(
            registry.validate(&request("off", "tcp", "")),
            ServiceDecision::Rejected {
                code: ErrorCode::ServiceDisabled,
                ..
            }
        ));
        assert!(matches!(
            registry.validate(&request("ssh", "udp", "")),
            ServiceDecision::Rejected {
                code: ErrorCode::ProtocolNotSupported,
                ..
            }
        ));
        assert!(matches!(
            registry.validate(&request("", "tcp", "")),
            ServiceDecision::Rejected {
                code: ErrorCode::NoError,
                ..
            }
        ));
    }

    #[test]
    fn enforces_the_service_password() {
        let registry = ServiceRegistry::from_server(&server_config());
        assert!(matches!(
            registry.validate(&request("dns", "udp", "")),
            ServiceDecision::Rejected {
                code: ErrorCode::PasswordRequiredError,
                ..
            }
        ));
        assert!(matches!(
            registry.validate(&request("dns", "udp", "wrong")),
            ServiceDecision::Rejected {
                code: ErrorCode::InvalidPassword,
                ..
            }
        ));
    }

    #[test]
    fn responses_carry_the_compression_decision() {
        let response = service_response(
            &request("ssh", "tcp", ""),
            &ServiceDecision::Ready {
                compress: true,
                target: "127.0.0.1:22".into(),
            },
        );
        assert!(response.success);
        assert_eq!(response.data.get("zstd").map(String::as_str), Some("true"));

        let response = service_response(
            &request("off", "tcp", ""),
            &ServiceDecision::Rejected {
                code: ErrorCode::ServiceDisabled,
                message: "disabled".into(),
            },
        );
        assert!(!response.success);
        assert_eq!(response.error_kind(), Some(ErrorCode::ServiceDisabled));
    }

    #[tokio::test]
    async fn verification_keeps_the_heartbeat_alive() {
        let (a, b) = tokio::io::duplex(2048);
        let mut client = ControlStream::new(a);
        let mut server = ControlStream::new(b);
        let service = LocalServiceConfig {
            name: "ssh".into(),
            local: "127.0.0.1:2222".into(),
            password: Default::default(),
            password_env: None,
            password_file: None,
            protocol: vec!["tcp".into()],
            enabled: true,
        };

        let verify = verify_services(&mut client, std::slice::from_ref(&service));
        let serve = async {
            let request = server.recv().await.unwrap();
            let mut ping = UnifiedMessage::with_type(MessageType::Heartbeat);
            ping.message = "ping".into();
            ping.ttl_ms = DEFAULT_TTL_MS;
            server.send(&ping).await.unwrap();
            let pong = server.recv().await.unwrap();
            assert_eq!(pong.message, "pong");
            let response = service_response(
                &request,
                &ServiceDecision::Ready {
                    compress: true,
                    target: "127.0.0.1:22".into(),
                },
            );
            server.send(&response).await.unwrap();
        };

        let (result, ()) = tokio::join!(verify, serve);
        let compression = result.unwrap();
        assert_eq!(
            compression.get(&("ssh".to_string(), "tcp".to_string())),
            Some(&true)
        );
    }
}
