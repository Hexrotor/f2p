//! Server password authentication on the control stream.

use std::time::Duration;

use f2p_proto::{DEFAULT_TTL_MS, MessageType, UnifiedMessage, read_message_limited, write_message};
use tokio::io::{AsyncRead, AsyncWrite};
use zeroize::{Zeroize, Zeroizing};

use crate::{
    control::{ControlStream, MAX_CONTROL_MESSAGE},
    error::{Error, Result},
};

pub const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
// The existing wire format distinguishes request expiry by this message.
const REQUEST_TIMEOUT_MESSAGE: &str = "timeout";

fn control_message(message_type: MessageType) -> UnifiedMessage {
    UnifiedMessage {
        r#type: message_type as i32,
        ttl_ms: DEFAULT_TTL_MS,
        ..UnifiedMessage::default()
    }
}

fn announcement(required: bool) -> UnifiedMessage {
    let mut announce = control_message(MessageType::PasswordRequired);
    announce.require_password = required;
    announce
}

fn response(accepted: bool) -> UnifiedMessage {
    let mut response = control_message(MessageType::AuthResponse);
    response.success = accepted;
    if !accepted {
        response.message = "invalid password".into();
    }
    response
}

fn timeout_response() -> UnifiedMessage {
    let mut response = control_message(MessageType::AuthResponse);
    response.message = REQUEST_TIMEOUT_MESSAGE.into();
    response
}

async fn decide_request(
    request: &UnifiedMessage,
    password: &str,
    password_hash: &str,
    limit: &tokio::sync::Semaphore,
) -> Result<bool> {
    if request.message_type() == Some(MessageType::ClientShutdown) {
        return Err(Error::Authentication(
            "client shut down during authentication".into(),
        ));
    }
    if request.message_type() != Some(MessageType::AuthRequest) {
        return Err(Error::Protocol(format!(
            "expected an authentication request, got {:?}",
            request.message_type()
        )));
    }
    if password_hash.is_empty() {
        return Ok(true);
    }
    if password.chars().count() > f2p_config::MAX_PASSWORD_CHARS
        || !password.chars().all(f2p_config::password_char_allowed)
    {
        return Ok(false);
    }

    let password = Zeroizing::new(password.to_owned());
    let hash = password_hash.to_string();
    let permit = limit
        .acquire()
        .await
        .map_err(|_| Error::Authentication("password verifier unavailable".into()))?;
    let verified =
        tokio::task::spawn_blocking(move || f2p_config::verify_password(password.as_str(), &hash))
            .await
            .map_err(|error| Error::Authentication(format!("password verifier failed: {error}")))?;
    drop(permit);
    Ok(verified)
}

/// Authenticates on a raw stream before a control reader is started.
///
/// Admission happens before a peer has proven anything, so the server reads
/// one bounded frame directly instead of allocating a reader task and its
/// queue for every connection that might never send a request.
pub async fn server_authenticate_stream<S>(
    stream: &mut S,
    password_hash: &str,
    limit: &tokio::sync::Semaphore,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let required = !password_hash.is_empty();
    tokio::time::timeout(AUTH_TIMEOUT, write_message(stream, &announcement(required)))
        .await
        .map_err(|_| Error::Timeout("authentication announcement"))??;

    let mut request = match tokio::time::timeout(
        AUTH_TIMEOUT,
        read_message_limited(stream, MAX_CONTROL_MESSAGE),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            let _ = tokio::time::timeout(AUTH_TIMEOUT, write_message(stream, &timeout_response()))
                .await;
            return Err(Error::Timeout("authentication request"));
        }
    };
    let password = Zeroizing::new(std::mem::take(&mut request.password));
    let accepted = decide_request(&request, &password, password_hash, limit).await?;
    tokio::time::timeout(AUTH_TIMEOUT, write_message(stream, &response(accepted)))
        .await
        .map_err(|_| Error::Timeout("authentication response"))??;

    if accepted {
        Ok(())
    } else {
        Err(Error::Authentication("invalid password".into()))
    }
}

/// Reads the server's password-requirement announcement.
pub async fn client_wait_for_password(control: &mut ControlStream) -> Result<bool> {
    let message = control
        .recv_timeout(AUTH_TIMEOUT)
        .await?
        .ok_or(Error::Timeout("password requirement"))?;
    if message.message_type() != Some(MessageType::PasswordRequired) {
        return Err(Error::Protocol(format!(
            "expected a password requirement, got {:?}",
            message.message_type()
        )));
    }
    Ok(message.require_password)
}

struct PasswordMessage(UnifiedMessage);

impl Drop for PasswordMessage {
    fn drop(&mut self) {
        self.0.password.zeroize();
    }
}

/// Sends the authentication request and checks the response.
pub async fn client_authenticate(control: &mut ControlStream, password: &str) -> Result<()> {
    let mut request = control_message(MessageType::AuthRequest);
    request.password = password.to_owned();
    let request = PasswordMessage(request);
    control.send(&request.0).await?;

    let response = control
        .recv_timeout(AUTH_TIMEOUT)
        .await?
        .ok_or(Error::Timeout("authentication response"))?;
    if response.message_type() != Some(MessageType::AuthResponse) {
        return Err(Error::Protocol(format!(
            "expected an authentication response, got {:?}",
            response.message_type()
        )));
    }
    if !response.success {
        if response.message == REQUEST_TIMEOUT_MESSAGE {
            return Err(Error::Timeout("authentication request"));
        }
        // A remote error message could echo the supplied password.
        return Err(Error::Authentication("server rejected the password".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ControlStream;
    use tokio::io::DuplexStream;

    fn pair() -> (DuplexStream, ControlStream) {
        let (server, client) = tokio::io::duplex(2048);
        (server, ControlStream::new(client))
    }

    #[tokio::test]
    async fn accepts_the_configured_password() {
        let (mut server, mut client) = pair();
        let limit = tokio::sync::Semaphore::new(1);
        let hash = f2p_config::hash_password("secret12").unwrap();
        let server_task = async {
            server_authenticate_stream(&mut server, &hash, &limit)
                .await
                .unwrap();
        };
        let client_task = async {
            assert!(
                client_wait_for_password(&mut client).await.unwrap(),
                "the server must announce the password requirement"
            );
            client_authenticate(&mut client, "secret12").await.unwrap();
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn server_reported_timeout_is_not_a_password_rejection() {
        let (mut server, mut client) = pair();
        let server_task = async {
            let request = read_message_limited(&mut server, MAX_CONTROL_MESSAGE)
                .await
                .unwrap();
            assert_eq!(request.message_type(), Some(MessageType::AuthRequest));
            write_message(&mut server, &timeout_response())
                .await
                .unwrap();
        };
        let (_, result) = tokio::join!(server_task, client_authenticate(&mut client, "secret12"));
        assert!(matches!(
            result,
            Err(Error::Timeout("authentication request"))
        ));
    }

    #[tokio::test]
    async fn rejects_a_wrong_password() {
        let (mut server, mut client) = pair();
        let limit = tokio::sync::Semaphore::new(1);
        let hash = f2p_config::hash_password("secret12").unwrap();
        let server_task = async {
            assert!(matches!(
                server_authenticate_stream(&mut server, &hash, &limit).await,
                Err(Error::Authentication(_))
            ));
        };
        let client_task = async {
            assert!(client_wait_for_password(&mut client).await.unwrap());
            assert!(matches!(
                client_authenticate(&mut client, "wrong").await,
                Err(Error::Authentication(_))
            ));
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn rejects_a_password_longer_than_the_bcrypt_limit() {
        let (mut server, mut client) = pair();
        let limit = tokio::sync::Semaphore::new(1);
        let prefix = "x".repeat(72);
        let hash = f2p_config::hash_password(&prefix).unwrap();
        let server_task = async {
            assert!(matches!(
                server_authenticate_stream(&mut server, &hash, &limit).await,
                Err(Error::Authentication(_))
            ));
        };
        let client_task = async {
            assert!(client_wait_for_password(&mut client).await.unwrap());
            assert!(matches!(
                client_authenticate(&mut client, &format!("{prefix}y")).await,
                Err(Error::Authentication(_))
            ));
        };
        tokio::join!(server_task, client_task);
    }

    #[tokio::test]
    async fn no_password_accepts_an_empty_request() {
        let (mut server, mut client) = pair();
        let limit = tokio::sync::Semaphore::new(1);
        let server_task = async {
            server_authenticate_stream(&mut server, "", &limit)
                .await
                .unwrap();
        };
        let client_task = async {
            assert!(!client_wait_for_password(&mut client).await.unwrap());
            client_authenticate(&mut client, "").await.unwrap();
        };
        tokio::join!(server_task, client_task);
    }
}
