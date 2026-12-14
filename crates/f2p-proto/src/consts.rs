//! Constants shared by both sides of the f2p-forward protocol.

/// The base libp2p protocol identifier.
pub const PROTOCOL_BASE: &str = "f2p-forward/0.2.0";

/// The agent string reported through identify.
pub const USER_AGENT: &str = "f2p/0.3.0";

/// Upper bound for one length-prefixed message.
pub const MAX_MESSAGE_SIZE: usize = 4 << 20;

/// Default lifetime of a queued control message.
pub const DEFAULT_TTL_MS: u32 = 30_000;
pub const MAX_TTL_MS: u32 = 60_000;
pub const MIN_TTL_MS: u32 = 1_000;

/// Normalizes a configured protocol base: one leading slash, no trailing
/// slash, and the built-in identifier when the setting is empty.
pub fn normalize_base(base: &str) -> String {
    if base.is_empty() {
        return format!("/{PROTOCOL_BASE}");
    }
    let mut out = base.to_string();
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    while out.ends_with('/') {
        out.pop();
    }
    out
}

pub fn control_protocol(base: &str) -> String {
    format!("{}/control", normalize_base(base))
}

pub fn data_protocol(base: &str) -> String {
    format!("{}/data", normalize_base(base))
}

pub fn data_zstd_protocol(base: &str) -> String {
    format!("{}/data+zstd", normalize_base(base))
}

pub fn signaling_protocol(base: &str) -> String {
    format!("{}/holepunch", normalize_base(base))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_names_normalize_configured_bases() {
        assert_eq!(normalize_base(""), "/f2p-forward/0.2.0");
        assert_eq!(normalize_base("f2p-forward/0.2.0"), "/f2p-forward/0.2.0");
        assert_eq!(normalize_base("/f2p-forward/0.2.0/"), "/f2p-forward/0.2.0");
        assert_eq!(control_protocol(""), "/f2p-forward/0.2.0/control");
        assert_eq!(data_protocol(""), "/f2p-forward/0.2.0/data");
        assert_eq!(data_zstd_protocol(""), "/f2p-forward/0.2.0/data+zstd");
        assert_eq!(signaling_protocol(""), "/f2p-forward/0.2.0/holepunch");
        assert_eq!(
            control_protocol("/custom/"),
            "/custom/control",
            "a configured base replaces the default"
        );
    }
}
