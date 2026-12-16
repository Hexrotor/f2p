//! Constants shared by both sides of the f2p-forward protocol.

/// The libp2p protocol base. The version is part of every stream protocol and
/// changes whenever the wire format changes; both peers must run a matching
/// f2p release.
pub const PROTOCOL_BASE: &str = "f2p-forward/0.3.0";

/// The agent string reported through identify.
pub const USER_AGENT: &str = "f2p/0.3.3";

/// Upper bound for one length-prefixed message.
pub const MAX_MESSAGE_SIZE: usize = 4 << 20;

/// Default lifetime of a queued control message.
pub const DEFAULT_TTL_MS: u32 = 30_000;
pub const MAX_TTL_MS: u32 = 60_000;
pub const MIN_TTL_MS: u32 = 1_000;

pub fn control_protocol() -> String {
    format!("/{PROTOCOL_BASE}/control")
}

pub fn data_protocol() -> String {
    format!("/{PROTOCOL_BASE}/data")
}

pub fn data_zstd_protocol() -> String {
    format!("/{PROTOCOL_BASE}/data+zstd")
}

pub fn signaling_protocol() -> String {
    format!("/{PROTOCOL_BASE}/holepunch")
}

/// Lightweight pre-query used while waiting for a direct upgrade: the server
/// answers with its current NAT type before the full punch negotiation starts.
pub fn nat_protocol() -> String {
    format!("/{PROTOCOL_BASE}/nat")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_names_use_the_builtin_versioned_base() {
        assert_eq!(PROTOCOL_BASE, "f2p-forward/0.3.0");
        assert_eq!(control_protocol(), "/f2p-forward/0.3.0/control");
        assert_eq!(data_protocol(), "/f2p-forward/0.3.0/data");
        assert_eq!(data_zstd_protocol(), "/f2p-forward/0.3.0/data+zstd");
        assert_eq!(signaling_protocol(), "/f2p-forward/0.3.0/holepunch");
        assert_eq!(nat_protocol(), "/f2p-forward/0.3.0/nat");
    }
}
