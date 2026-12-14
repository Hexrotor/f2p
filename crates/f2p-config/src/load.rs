//! Loading, normalizing and writing the TOML file.

use std::{
    collections::HashSet,
    fs,
    io::Write as _,
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
};

use libp2p_identity::{Keypair, PeerId};
use serde::Serialize;

use crate::{
    IdentityConfig, LocalServiceConfig, ServerConfig, ServiceConfig,
    error::{Error, Result},
    identity::{GeneratedIdentity, decode_keypair, peer_id_of},
    password::verify_password,
    schema::{ClientConfig, CommonConfig, Config},
};

/// Listen addresses written into a new configuration. Only transports this
/// build implements are listed; existing files may contain other entries and
/// are filtered when the host is built.
pub const DEFAULT_LISTEN: [&str; 4] = [
    "/ip4/0.0.0.0/tcp/0",
    "/ip6/::/tcp/0",
    "/ip4/0.0.0.0/udp/0/quic-v1",
    "/ip6/::/udp/0/quic-v1",
];

const DEFAULT_ZSTD_LEVEL: i32 = 15;
const DEFAULT_ZSTD_MIN_B: i32 = 256;
const DEFAULT_ZSTD_CHUNK_KB: i32 = 32;
const MIN_ZSTD_LEVEL: i32 = 1;
const MAX_ZSTD_LEVEL: i32 = 20;
const MIN_ZSTD_MIN_B: i32 = 32;
const MAX_ZSTD_MIN_B: i32 = 2048;
const MIN_ZSTD_CHUNK_KB: i32 = 8;
const MAX_ZSTD_CHUNK_KB: i32 = 128;

const HEADER: &str = "\
# f2p configuration
#
# Keep this file private. Share the server Peer ID, not the private key.
# Match services by name. Set enabled = true on both ends to forward a service.
# target is reached from the server; local is bound on the client.
# [client] and each service accept one of password (plain text), password_env
# or password_file (relative to this config). Omit all three in [client] to prompt.
# server.compress: compress forwarded data streams (default true for servers).
# service.compress: per-service override; omit to inherit the server setting.
# common.zstd_level: 1..20 (default 15).
# common.zstd_min_size_b: 32..2048 (default 256), below the chunk size.
# common.zstd_chunk_size_kb: 8..128 (default 32).
";

/// Parses TOML without echoing the offending source line. A syntax error on
/// the identity line must not print the private key to a terminal or log.
fn parse_toml_tracked<T: serde::de::DeserializeOwned>(text: &str) -> Result<(T, Vec<String>)> {
    let deserializer = toml::de::Deserializer::parse(text).map_err(toml_error)?;
    let mut unknown = Vec::new();
    let value = serde_ignored::deserialize(deserializer, |path| unknown.push(path.to_string()))
        .map_err(toml_error)?;
    Ok((value, unknown))
}

fn toml_error(error: toml::de::Error) -> Error {
    let location = error
        .span()
        .map(|span| format!(" at byte {}", span.start))
        .unwrap_or_default();
    Error::TomlDecode(format!("{}{location}", redact_quoted(error.message())))
}

/// Removes string contents from a deserializer message. Type errors quote
/// the offending value, which may be a private key or a password.
fn redact_quoted(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut quote = None;
    let mut escaped = false;
    for character in message.chars() {
        match quote {
            None => {
                out.push(character);
                if character == '"' || character == '\'' {
                    quote = Some(character);
                }
            }
            Some(delimiter) => {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == delimiter {
                    out.push_str("<redacted>");
                    out.push(delimiter);
                    quote = None;
                }
            }
        }
    }
    out
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let text = fs::read_to_string(&path)?;
        let mut config = Self::from_toml(&text)?;
        config.config_dir = path.parent().unwrap_or(Path::new(".")).to_owned();
        Ok(config)
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let raw: toml::Value = toml::from_str(text).map_err(toml_error)?;
        let (mut config, unknown): (Self, Vec<String>) = parse_toml_tracked(text)?;
        for key in &unknown {
            tracing::warn!(key = %key, "ignoring an unknown configuration key");
        }
        config.unknown_keys = unknown;
        config.normalize(&raw);
        Ok(config)
    }

    /// Applies the presence-sensitive defaults that cannot be expressed by
    /// serde alone: server compression and the zstd ranges.
    fn normalize(&mut self, raw: &toml::Value) {
        self.has_server_section = raw.get("server").is_some();
        self.has_client_section = raw.get("client").is_some();
        if (self.is_server || self.has_server_section)
            && get_path(raw, &["server", "compress"]).is_none()
        {
            self.server.compress = true;
        }

        let has_level = get_path(raw, &["common", "zstd_level"]).is_some();
        let has_min = get_path(raw, &["common", "zstd_min_size_b"]).is_some();
        let has_chunk = get_path(raw, &["common", "zstd_chunk_size_kb"]).is_some();

        let mut level = if has_level {
            self.common.zstd_level
        } else {
            DEFAULT_ZSTD_LEVEL
        };
        let mut min_b = if has_min {
            self.common.zstd_min_size_b
        } else {
            DEFAULT_ZSTD_MIN_B
        };
        let mut chunk_kb = if has_chunk {
            self.common.zstd_chunk_size_kb
        } else {
            DEFAULT_ZSTD_CHUNK_KB
        };

        chunk_kb = chunk_kb.clamp(MIN_ZSTD_CHUNK_KB, MAX_ZSTD_CHUNK_KB);
        min_b = min_b.clamp(MIN_ZSTD_MIN_B, MAX_ZSTD_MIN_B);
        level = level.clamp(MIN_ZSTD_LEVEL, MAX_ZSTD_LEVEL);

        let chunk_b = chunk_kb * 1024;
        if min_b >= chunk_b {
            min_b = (chunk_b - 1).max(MIN_ZSTD_MIN_B);
        }

        self.common.zstd_level = level;
        self.common.zstd_min_size_b = min_b;
        self.common.zstd_chunk_size_kb = chunk_kb;

        for service in &mut self.server.services {
            dedup_preserving_order(&mut service.protocol);
        }
        for service in &mut self.client.services {
            dedup_preserving_order(&mut service.protocol);
        }
    }

    /// Checks the role-specific service table. Identity is handled by
    /// [`Config::ensure_identity`].
    pub fn validate(&self) -> Result<()> {
        if self.is_server {
            if self.server.services.is_empty() {
                return Err(Error::Invalid(
                    "server must have at least one service".into(),
                ));
            }
            // The registry indexes all entries by name, including disabled ones.
            let mut names = HashSet::new();
            for service in &self.server.services {
                if service.name.is_empty() {
                    return Err(Error::Invalid("service name cannot be empty".into()));
                }
                if !names.insert(&service.name) {
                    return Err(Error::Invalid(format!(
                        "duplicate server service '{}'; list multiple protocols in one entry",
                        service.name
                    )));
                }
                if service.target.is_empty() {
                    return Err(Error::Invalid(format!(
                        "service '{}' target address cannot be empty",
                        service.name
                    )));
                }
                validate_protocols(&service.protocol, &service.name)?;
                service.password.validate(
                    service.password_env.as_deref(),
                    service.password_file.as_deref(),
                    &format!("server service '{}'", service.name),
                )?;
            }
        } else {
            self.client.password.validate(
                self.client.password_env.as_deref(),
                self.client.password_file.as_deref(),
                "client",
            )?;
            self.client.password.validate_inline_connection()?;
            if self.client.server_id.is_empty() {
                return Err(Error::Invalid(
                    "client server peer id must be provided".into(),
                ));
            }
            self.client
                .server_id
                .parse::<PeerId>()
                .map_err(|error| Error::PeerId(error.to_string()))?;
            if self.client.services.is_empty() {
                return Err(Error::Invalid(
                    "client must have at least one local service".into(),
                ));
            }
            for service in &self.client.services {
                if service.name.is_empty() {
                    return Err(Error::Invalid("remote service name cannot be empty".into()));
                }
                if service.local.is_empty() {
                    return Err(Error::Invalid("local address cannot be empty".into()));
                }
                validate_protocols(&service.protocol, &service.name)?;
                service.password.validate(
                    service.password_env.as_deref(),
                    service.password_file.as_deref(),
                    &format!("client service '{}'", service.name),
                )?;
            }
        }
        if !self.common.stun_servers.is_empty() {
            if self.common.stun_servers.len() < 2 {
                return Err(Error::Invalid(
                    "stun_servers needs at least two entries for NAT classification".into(),
                ));
            }
            let mut seen = HashSet::new();
            for server in &self.common.stun_servers {
                let Some(endpoint) = normalize_stun_endpoint(server) else {
                    return Err(Error::Invalid(format!(
                        "invalid stun server '{server}': expected host:port"
                    )));
                };
                if !seen.insert(endpoint) {
                    return Err(Error::Invalid(format!(
                        "duplicate stun server '{server}'; endpoints must be distinct"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Ensures the identity block is internally consistent. If both fields
    /// are empty a pair is generated; if the key is present the configured
    /// peer id must match it.
    pub fn ensure_identity(&mut self) -> Result<()> {
        if self.identity.private_key.is_empty() {
            if !self.identity.peer_id.is_empty() {
                return Err(Error::Invalid(
                    "identity.peer_id is set but identity.private_key is missing".into(),
                ));
            }
            let generated = GeneratedIdentity::generate()?;
            self.identity.private_key = generated.private_key;
            self.identity.peer_id = generated.peer_id;
            return Ok(());
        }

        let keypair = decode_keypair(&self.identity.private_key)?;
        let derived = peer_id_of(&keypair).to_string();
        if self.identity.peer_id.is_empty() {
            self.identity.peer_id = derived;
            return Ok(());
        }
        let configured = self
            .identity
            .peer_id
            .parse::<PeerId>()
            .map_err(|error| Error::PeerId(error.to_string()))?;
        if configured.to_string() != derived {
            return Err(Error::PeerIdMismatch {
                configured: self.identity.peer_id.clone(),
                derived,
            });
        }
        Ok(())
    }

    /// Decodes the identity key and checks it against `identity.peer_id`.
    pub fn identity_keypair(&self) -> Result<Keypair> {
        let keypair = decode_keypair(&self.identity.private_key)?;
        let derived = peer_id_of(&keypair).to_string();
        if !self.identity.peer_id.is_empty() && self.identity.peer_id != derived {
            return Err(Error::PeerIdMismatch {
                configured: self.identity.peer_id.clone(),
                derived,
            });
        }
        Ok(keypair)
    }

    /// Resolve passwords only at startup. Loading and saving for identity or
    /// password maintenance must not require access to external secrets.
    pub fn prepare(&mut self) -> Result<Keypair> {
        for service in &mut self.server.services {
            dedup_preserving_order(&mut service.protocol);
        }
        for service in &mut self.client.services {
            dedup_preserving_order(&mut service.protocol);
        }
        self.validate()?;
        self.ensure_identity()?;
        if self.is_server {
            for service in self.server.services.iter_mut().filter(|s| s.enabled) {
                service.password.resolve(
                    service.password_env.as_deref(),
                    service.password_file.as_deref(),
                    &self.config_dir,
                    &format!("server service '{}'", service.name),
                )?;
            }
        } else {
            let client = &mut self.client;
            client.password.resolve(
                client.password_env.as_deref(),
                client.password_file.as_deref(),
                &self.config_dir,
                "client",
            )?;
            client.password.validate_connection()?;
            for service in client.services.iter_mut().filter(|s| s.enabled) {
                service.password.resolve(
                    service.password_env.as_deref(),
                    service.password_file.as_deref(),
                    &self.config_dir,
                    &format!("client service '{}'", service.name),
                )?;
            }
        }
        self.identity_keypair()
    }

    pub fn server_password_matches(&self, password: &str) -> bool {
        verify_password(password, &self.server.password_hash)
    }

    pub fn to_toml(&self) -> Result<String> {
        if !self.unknown_keys.is_empty() {
            return Err(Error::Invalid(format!(
                "refusing to rewrite a configuration with unknown keys: {}",
                self.unknown_keys.join(", ")
            )));
        }
        // Generate only the active section, but never drop settings for the
        // other mode when saving an existing identity or password change.
        let body = toml::to_string_pretty(&ConfigFile {
            is_server: self.is_server,
            identity: &self.identity,
            server: (self.is_server
                || self.has_server_section
                || self.server != ServerConfig::default())
            .then_some(&self.server),
            client: (!self.is_server
                || self.has_client_section
                || self.client != ClientConfig::default())
            .then_some(&self.client),
            common: &self.common,
        })?;
        Ok(format!("{HEADER}\n{body}"))
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let text = self.to_toml()?;
        write_private_file(path, text.as_bytes())
    }
}

impl ServerConfig {
    /// Example services used by the interactive generator. They are disabled
    /// by default, so the generated file never forwards anything until the
    /// operator opts in.
    pub fn with_examples() -> Self {
        Self {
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
                    enabled: false,
                    compress: None,
                },
                ServiceConfig {
                    name: "bedrock".into(),
                    target: "127.0.0.1:19132".into(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into(), "udp".into()],
                    enabled: false,
                    compress: Some(false),
                },
            ],
        }
    }
}

impl ClientConfig {
    pub fn with_examples(server_id: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into(),
            password: Default::default(),
            password_env: None,
            password_file: None,
            server_addrs: Vec::new(),
            services: vec![
                LocalServiceConfig {
                    name: "ssh".into(),
                    local: "127.0.0.1:2222".into(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into()],
                    enabled: false,
                },
                LocalServiceConfig {
                    name: "bedrock".into(),
                    local: "127.0.0.1:19132".into(),
                    password: Default::default(),
                    password_env: None,
                    password_file: None,
                    protocol: vec!["tcp".into(), "udp".into()],
                    enabled: false,
                },
            ],
        }
    }
}

#[derive(Serialize)]
struct ConfigFile<'a> {
    is_server: bool,
    identity: &'a IdentityConfig,
    server: Option<&'a ServerConfig>,
    client: Option<&'a ClientConfig>,
    common: &'a CommonConfig,
}

fn normalize_stun_endpoint(endpoint: &str) -> Option<String> {
    if endpoint.is_empty()
        || endpoint != endpoint.trim()
        || endpoint.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (host, port) = endpoint.rsplit_once(':')?;
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
    if let Some(inner) = host.strip_prefix('[') {
        let inner = inner.strip_suffix(']')?;
        if inner.contains(['[', ']']) {
            return None;
        }
        let address: Ipv6Addr = inner.parse().ok()?;
        return Some(format!("[{address}]:{port}"));
    }
    if host.is_empty() || host.contains([':', '[', ']']) {
        return None;
    }
    let labels_valid = host
        .split('.')
        .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'));
    if !labels_valid
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
    {
        return None;
    }
    if let Ok(address) = host.parse::<Ipv4Addr>() {
        return Some(format!("{address}:{port}"));
    }
    Some(format!("{}:{port}", host.to_ascii_lowercase()))
}

fn dedup_preserving_order(values: &mut Vec<String>) {
    let mut seen = HashSet::new();
    values.retain(|value| seen.insert(value.clone()));
}

fn validate_protocols(protocols: &[String], service_name: &str) -> Result<()> {
    if protocols.is_empty() {
        return Err(Error::Invalid(format!(
            "service '{service_name}' must list at least one protocol"
        )));
    }
    for protocol in protocols {
        if protocol != "tcp" && protocol != "udp" {
            return Err(Error::Invalid(format!(
                "service '{service_name}' protocol must be tcp or udp, got '{protocol}'"
            )));
        }
    }
    Ok(())
}

fn get_path<'a>(value: &'a toml::Value, path: &[&str]) -> Option<&'a toml::Value> {
    let mut current = value;
    for key in path {
        current = current.as_table()?.get(*key)?;
    }
    Some(current)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    let temporary = parent.join(format!(".{name}.{}.tmp", std::process::id()));

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    if let Err(error) = file
        .write_all(bytes)
        .and_then(|_| file.flush())
        .and_then(|_| file.sync_all())
    {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    drop(file);

    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        // Make the rename durable before the caller reports success.
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

/// Re-exported for callers that build a path relative to the executable.
pub fn default_config_path() -> PathBuf {
    PathBuf::from("config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER_TOML: &str = r#"
is_server = true

[identity]
private_key = ""
peer_id = ""

[server]
services = [
  { name = "ssh", target = "127.0.0.1:22", protocol = ["tcp"], enabled = false },
]
"#;

    #[test]
    fn duplicate_service_protocols_are_deduplicated() {
        let text = SERVER_TOML.replace("[\"tcp\"]", "[\"tcp\", \"tcp\", \"udp\"]");
        let config = Config::from_toml(&text).unwrap();
        assert_eq!(config.server.services[0].protocol, ["tcp", "udp"]);

        let mut programmatic = Config {
            is_server: true,
            server: ServerConfig::with_examples(),
            common: CommonConfig::for_generation(),
            ..Config::default()
        };
        programmatic.server.services[0].protocol = vec!["udp".into(), "udp".into(), "tcp".into()];
        programmatic.prepare().unwrap();
        assert_eq!(programmatic.server.services[0].protocol, ["udp", "tcp"]);
    }

    #[test]
    fn stun_servers_must_be_distinct_valid_endpoints() {
        let with_servers = |servers: &str| {
            Config::from_toml(&SERVER_TOML.replace(
                "[identity]",
                &format!("[common]\nstun_servers = {servers}\n\n[identity]"),
            ))
            .unwrap()
        };
        assert!(
            with_servers("[\"stun.a:3478\", \"stun.b:3478\"]")
                .validate()
                .is_ok()
        );
        assert!(
            with_servers("[\"stun.a:3478\", \"STUN.A:3478\"]")
                .validate()
                .is_err()
        );
        assert!(
            with_servers("[\"stun.a:0\", \"stun.b:3478\"]")
                .validate()
                .is_err()
        );
        assert!(
            with_servers("[\"stun.a\", \"stun.b:3478\"]")
                .validate()
                .is_err()
        );
        assert!(
            with_servers("[\" stun.a:3478\", \"stun.b:3478\"]")
                .validate()
                .is_err()
        );
        assert!(
            with_servers("[\"stun.a:+3478\", \"stun.b:3478\"]")
                .validate()
                .is_err()
        );
        assert!(
            with_servers("[\"2001:db8::1:3478\", \"stun.b:3478\"]")
                .validate()
                .is_err()
        );
        assert!(
            with_servers("[\"[2001:db8::1]:3478\", \"stun.b:3478\"]")
                .validate()
                .is_ok()
        );
        for invalid in [
            "[\"[]:3478\", \"stun.b:3478\"]",
            "[\"[stun.a]:3478\", \"stun.b:3478\"]",
            "[\"[::1][::2]:3478\", \"stun.b:3478\"]",
            "[\"stun.a:3478\", \"[2001:db8::1]:3478\", \"[2001:0db8:0:0:0:0:0:1]:3478\"]",
        ] {
            assert!(
                with_servers(invalid).validate().is_err(),
                "endpoint list must be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn server_compression_defaults_on_and_can_be_disabled() {
        let config = Config::from_toml(SERVER_TOML).unwrap();
        assert!(config.server.compress);

        let explicit = SERVER_TOML.replace("[server]", "[server]\ncompress = false");
        assert!(!Config::from_toml(&explicit).unwrap().server.compress);
    }

    #[test]
    fn zstd_defaults_apply_only_when_the_key_is_absent() {
        let config = Config::from_toml(SERVER_TOML).unwrap();
        assert_eq!(config.common.zstd_level, 15);
        assert_eq!(config.common.zstd_min_size_b, 256);
        assert_eq!(config.common.zstd_chunk_size_kb, 32);

        let with_zeros = SERVER_TOML.replace(
            "[identity]",
            "[common]\nzstd_level = 0\nzstd_min_size_b = 0\nzstd_chunk_size_kb = 0\n\n[identity]",
        );
        let config = Config::from_toml(&with_zeros).unwrap();
        assert_eq!(config.common.zstd_level, 1);
        assert_eq!(config.common.zstd_min_size_b, 32);
        assert_eq!(config.common.zstd_chunk_size_kb, 8);
    }

    #[test]
    fn zstd_values_are_clamped_to_the_documented_ranges() {
        let text = SERVER_TOML.replace(
            "[identity]",
            "[common]\nzstd_level = 99\nzstd_min_size_b = 99999\nzstd_chunk_size_kb = 999\n\n[identity]",
        );
        let config = Config::from_toml(&text).unwrap();
        assert_eq!(config.common.zstd_level, 20);
        assert_eq!(config.common.zstd_min_size_b, 2048);
        assert_eq!(config.common.zstd_chunk_size_kb, 128);
    }

    #[test]
    fn identity_is_generated_when_both_fields_are_empty() {
        let mut config = Config::from_toml(SERVER_TOML).unwrap();
        config.ensure_identity().unwrap();
        assert!(!config.identity.private_key.is_empty());
        assert!(!config.identity.peer_id.is_empty());
        let keypair = config.identity_keypair().unwrap();
        assert_eq!(
            keypair.public().to_peer_id().to_string(),
            config.identity.peer_id
        );
    }

    #[test]
    fn a_peer_id_mismatch_is_rejected() {
        let mut first = Config::from_toml(SERVER_TOML).unwrap();
        first.ensure_identity().unwrap();
        let mut second = Config::from_toml(SERVER_TOML).unwrap();
        second.ensure_identity().unwrap();

        first.identity.peer_id = second.identity.peer_id.clone();
        assert!(matches!(
            first.identity_keypair(),
            Err(Error::PeerIdMismatch { .. })
        ));
    }

    #[test]
    fn a_missing_key_with_a_configured_peer_id_is_rejected() {
        let mut config = Config::from_toml(SERVER_TOML).unwrap();
        config.identity.peer_id = GeneratedIdentity::generate().unwrap().peer_id;
        assert!(matches!(config.ensure_identity(), Err(Error::Invalid(_))));
    }

    #[test]
    fn validates_role_specific_services() {
        let config = Config::from_toml(SERVER_TOML).unwrap();
        assert!(config.validate().is_ok());

        let no_services = SERVER_TOML.replace(
            "services = [\n  { name = \"ssh\", target = \"127.0.0.1:22\", protocol = [\"tcp\"], enabled = false },\n]",
            "services = []",
        );
        assert!(Config::from_toml(&no_services).unwrap().validate().is_err());

        let bad_protocol = SERVER_TOML.replace("[\"tcp\"]", "[\"sctp\"]");
        assert!(
            Config::from_toml(&bad_protocol)
                .unwrap()
                .validate()
                .is_err()
        );

        let peer_id = GeneratedIdentity::generate().unwrap().peer_id;
        let client = format!(
            r#"
is_server = false

[client]
server_id = "{peer_id}"
services = [
  {{ name = "ssh", local = "127.0.0.1:2222", protocol = ["tcp"], enabled = true }},
]
"#
        );
        assert!(Config::from_toml(&client).unwrap().validate().is_ok());
        let missing_server =
            client.replace(&format!("server_id = \"{peer_id}\""), "server_id = \"\"");
        assert!(
            Config::from_toml(&missing_server)
                .unwrap()
                .validate()
                .is_err()
        );
    }

    #[test]
    fn a_disabled_service_cannot_shadow_another_service() {
        let mut config = Config::from_toml(SERVER_TOML).unwrap();
        let mut other = config.server.services[0].clone();
        other.enabled = false;
        other.protocol = vec!["udp".into()];
        config.server.services[0].enabled = true;
        config.server.services.push(other);
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("duplicate server service 'ssh'"), "{error}");
    }

    #[test]
    fn identity_save_preserves_the_other_mode_without_resolving_it() {
        let mut config = Config::from_toml(&format!(
            "{SERVER_TOML}\n[client]\npassword_file = 'not-used-in-server-mode'\n"
        ))
        .unwrap();
        config.client.server_id = GeneratedIdentity::generate().unwrap().peer_id;
        config.prepare().unwrap();
        let saved = config.to_toml().unwrap();
        assert_eq!(Config::from_toml(&saved).unwrap(), config);
        config.is_server = false;
        let saved = config.to_toml().unwrap();
        assert_eq!(Config::from_toml(&saved).unwrap(), config);
    }

    #[test]
    fn saving_a_client_preserves_explicitly_disabled_server_compression() {
        let config = Config::from_toml("[server]\ncompress = false\n").unwrap();
        let saved: toml::Value = toml::from_str(&config.to_toml().unwrap()).unwrap();
        assert_eq!(saved["server"]["compress"].as_bool(), Some(false));
    }

    #[test]
    fn save_and_load_round_trip() {
        let mut config = Config::from_toml(SERVER_TOML).unwrap();
        config.ensure_identity().unwrap();
        config.server.password_hash = crate::password::hash_password("secret").unwrap();
        let text = config.to_toml().unwrap();
        let reloaded = Config::from_toml(&text).unwrap();
        assert_eq!(reloaded, config);
        assert!(text.contains("[[server.services]]"));
        assert!(reloaded.server_password_matches("secret"));
        assert!(!reloaded.server_password_matches("wrong"));
    }

    #[test]
    fn unknown_keys_are_ignored_for_forward_compatibility() {
        let text = SERVER_TOML.replace("is_server = true", "is_server = true\nfuture_key = 42");
        let config = Config::from_toml(&text).unwrap();
        assert!(config.is_server);
        assert_eq!(config.unknown_keys, ["future_key"]);
        assert!(config.to_toml().is_err());
    }

    #[test]
    fn a_toml_error_does_not_echo_the_private_key() {
        let text = r#"
is_server = false

[identity]
private_key = "do-not-print-this-key"
private_key = "do-not-print-this-key"
peer_id = ""
"#;
        let message = Config::from_toml(text).unwrap_err().to_string();
        assert!(!message.contains("do-not-print-this-key"), "{message}");

        let text = r#"
is_server = false
identity = "do-not-print-this-key"
"#;
        let message = Config::from_toml(text).unwrap_err().to_string();
        assert!(!message.contains("do-not-print-this-key"), "{message}");
    }

    #[test]
    fn generated_services_match_on_both_ends() {
        let server = ServerConfig::with_examples();
        let client = ClientConfig::with_examples("server");
        assert_eq!(server.services.len(), client.services.len());
        for local in &client.services {
            let remote = server
                .services
                .iter()
                .find(|s| s.name == local.name)
                .unwrap();
            assert_eq!(local.protocol, remote.protocol);
            assert!(remote.password.is_empty() && local.password.is_empty());
        }
        let game = server
            .services
            .iter()
            .find(|s| s.name == "bedrock")
            .unwrap();
        assert_eq!(game.protocol, ["tcp", "udp"]);
        assert_eq!(game.compress, Some(false));
        assert_eq!(game.target, "127.0.0.1:19132");
    }

    #[test]
    fn generated_examples_are_valid_and_disabled() {
        let mut config = Config {
            is_server: true,
            server: ServerConfig::with_examples(),
            common: CommonConfig::for_generation(),
            ..Config::default()
        };
        assert!(config.prepare().is_ok());
        assert!(
            config
                .server
                .services
                .iter()
                .all(|service| !service.enabled)
        );

        let mut client = Config {
            is_server: false,
            client: ClientConfig::with_examples(GeneratedIdentity::generate().unwrap().peer_id),
            common: CommonConfig::for_generation(),
            ..Config::default()
        };
        assert!(client.prepare().is_ok());
        assert!(
            client
                .client
                .services
                .iter()
                .all(|service| !service.enabled)
        );
    }
}
