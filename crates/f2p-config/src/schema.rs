//! TOML schema. Field names are part of the file format.

use std::{fmt, path::PathBuf};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::Password;

/// Top-level configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub is_server: bool,
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub common: CommonConfig,
    /// Paths of keys the loaded file contained but this version does not
    /// understand. Saving refuses to drop them silently.
    #[serde(skip)]
    pub unknown_keys: Vec<String>,
    /// Retired keys found on load. They are warned about and dropped on save.
    #[serde(skip)]
    pub removed_keys: Vec<String>,
    /// Base for relative password files. In-memory configs use the working directory.
    #[serde(skip)]
    pub config_dir: PathBuf,
    /// Preserve explicitly supplied sections even if all fields equal their defaults.
    #[serde(skip)]
    pub has_server_section: bool,
    #[serde(skip)]
    pub has_client_section: bool,
}

/// Long-term identity. The private key is a base64-encoded libp2p key.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityConfig {
    #[serde(default)]
    pub private_key: String,
    #[serde(default)]
    pub peer_id: String,
}

impl fmt::Debug for IdentityConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let private_key = if self.private_key.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("IdentityConfig")
            .field("private_key", &private_key)
            .field("peer_id", &self.peer_id)
            .finish()
    }
}

impl Drop for IdentityConfig {
    fn drop(&mut self) {
        self.private_key.zeroize();
    }
}

/// Server-only settings.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password_hash: String,
    #[serde(default)]
    pub compress: bool,
    #[serde(default)]
    pub services: Vec<ServiceConfig>,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let password_hash = if self.password_hash.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("ServerConfig")
            .field("password_hash", &password_hash)
            .field("compress", &self.compress)
            .field("services", &self.services)
            .finish()
    }
}

/// A service exported by a server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub target: String,
    #[serde(default, skip_serializing_if = "Password::is_omitted")]
    pub password: Password,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_file: Option<String>,
    #[serde(default)]
    pub protocol: Vec<String>,
    #[serde(default)]
    pub enabled: bool,
    /// `None` inherits the server-level compression setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress: Option<bool>,
}

/// Client-only settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default)]
    pub server_id: String,
    #[serde(default, skip_serializing_if = "Password::is_omitted")]
    pub password: Password,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_file: Option<String>,
    /// Optional static server addresses. When empty the client uses the DHT.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_addrs: Vec<String>,
    #[serde(default)]
    pub services: Vec<LocalServiceConfig>,
}

/// A local listener that forwards to a server-side service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalServiceConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub local: String,
    #[serde(default, skip_serializing_if = "Password::is_omitted")]
    pub password: Password,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_file: Option<String>,
    #[serde(default)]
    pub protocol: Vec<String>,
    #[serde(default)]
    pub enabled: bool,
}

/// Settings shared by both roles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommonConfig {
    #[serde(default)]
    pub listen: Vec<String>,
    #[serde(default)]
    pub log_level: String,
    #[serde(default)]
    pub zstd_level: i32,
    #[serde(default)]
    pub zstd_min_size_b: i32,
    #[serde(default)]
    pub zstd_chunk_size_kb: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stun_servers: Vec<String>,
    /// Allow hole-punch targets in RFC1918/CGNAT space. This is appropriate
    /// for a private or LAN deployment; a public server should leave it off
    /// so peers cannot make it scan its own network.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_private_punch_targets: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl CommonConfig {
    /// Values written into a newly generated file. Reading an existing file
    /// does not apply these; only the presence-sensitive normalization does.
    pub fn for_generation() -> Self {
        Self {
            listen: crate::load::DEFAULT_LISTEN
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
            log_level: "info".to_string(),
            zstd_level: 15,
            zstd_min_size_b: 256,
            zstd_chunk_size_kb: 32,
            stun_servers: Vec::new(),
            allow_private_punch_targets: false,
        }
    }

    pub fn effective_log_level(&self) -> &str {
        if self.log_level.is_empty() {
            "info"
        } else {
            &self.log_level
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_secrets() {
        let identity = IdentityConfig {
            private_key: "secret".into(),
            peer_id: "12D3KooW".into(),
        };
        assert!(!format!("{identity:?}").contains("secret"));
        assert!(format!("{identity:?}").contains("redacted"));

        let server = ServerConfig {
            password_hash: "$2b$hash".into(),
            ..ServerConfig::default()
        };
        assert!(!format!("{server:?}").contains("$2b$hash"));

        let service = ServiceConfig {
            password: "hunter2".into(),
            ..ServiceConfig::default()
        };
        assert!(!format!("{service:?}").contains("hunter2"));
    }
}
