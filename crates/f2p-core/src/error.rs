//! Error type shared by the control and data paths.

use f2p_proto::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] f2p_config::Error),

    #[error(transparent)]
    Net(#[from] f2p_net::Error),

    #[error(transparent)]
    Host(#[from] f2p_net::P2pError),

    #[error(transparent)]
    Wire(#[from] f2p_proto::Error),

    #[error(transparent)]
    Punch(#[from] f2p_punch::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("the server requires a password")]
    PasswordRequired,

    #[error("password prompt cancelled")]
    PasswordCancelled,

    #[error("could not read password: {0}")]
    PasswordRead(String),

    #[error("authentication failed: {0}")]
    Authentication(String),

    #[error("server rejected the service request: {code:?} {message}")]
    Service { code: ErrorCode, message: String },

    #[error("the control stream closed while waiting for {0}")]
    ControlClosed(&'static str),

    #[error("timed out waiting for {0}")]
    Timeout(&'static str),

    #[error("heartbeat timed out")]
    HeartbeatTimeout,

    #[error("server is shutting down: {0}")]
    ServerShutdown(String),

    #[error("the connection is relay-only; a direct path is required")]
    RelayOnly,

    #[error("invalid protocol message: {0}")]
    Protocol(String),

    #[error("invalid server address: {0}")]
    InvalidAddress(String),

    #[error(
        "the server does not support protocol {protocol}; make sure server and client run the same f2p version"
    )]
    IncompatibleProtocol { protocol: String },

    #[error("could not bind an enabled local listener: {0}")]
    LocalListenerBind(#[source] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Invisible formatting characters that must not pass through a log or
/// terminal unchanged.
pub fn is_unsafe_format_character(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// Escapes control characters and bidi format characters from text supplied
/// by a peer before it reaches logs or a terminal. Printable non-ASCII text is
/// kept as-is so service names stay readable.
pub(crate) fn sanitized(text: &str) -> String {
    const MAX_CHARS: usize = 256;

    let mut out = String::with_capacity(text.len().min(MAX_CHARS));
    let mut written = 0usize;
    for character in text.chars() {
        if written >= MAX_CHARS {
            break;
        }
        if character.is_control() || is_unsafe_format_character(character) {
            for escaped in character.escape_default() {
                if written >= MAX_CHARS {
                    break;
                }
                out.push(escaped);
                written += 1;
            }
        } else {
            out.push(character);
            written += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::sanitized;

    #[test]
    fn sanitized_keeps_printable_text_and_escapes_format_characters() {
        assert_eq!(sanitized("服务端名称"), "服务端名称");
        let forged = sanitized("a\nb\u{202e}c\u{00ad}d");
        assert_eq!(forged, "a\\nb\\u{202e}c\\u{ad}d");
    }

    #[test]
    fn sanitized_bounds_the_output_length() {
        let long = "\u{7}".repeat(300);
        let escaped = sanitized(&long);
        assert!(!escaped.is_empty());
        assert!(escaped.chars().count() <= 256);
    }
}
