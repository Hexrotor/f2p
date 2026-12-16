use std::{fs, path::Path, process::Command};

use f2p_config::{Config, GeneratedIdentity};

fn client(connection: &str, service: &str) -> Config {
    let id = GeneratedIdentity::generate().unwrap().peer_id;
    let config = Config::from_toml(&format!(
        r#"
        [client]
        server_id = "{id}"
        {connection}
        [[client.services]]
        name = "example"
        local = "127.0.0.1:2222"
        protocol = ["tcp"]
        enabled = true
        {service}
    "#
    ))
    .unwrap();
    assert!(config.unknown_keys.is_empty());
    config
}

#[test]
fn inline_passwords_round_trip_but_debug_redacts_them() {
    let mut config = client(
        r#"password = "connection-secret""#,
        r#"password = "service-secret""#,
    );
    config.prepare().unwrap();
    let saved = config.to_toml().unwrap();
    assert_eq!(Config::from_toml(&saved).unwrap(), config);
    for value in ["connection-secret", "service-secret"] {
        assert!(saved.contains(value));
        assert!(!format!("{config:?}").contains(value));
    }
}

#[test]
fn password_sources_are_mutually_exclusive_per_entry() {
    for fields in [
        "password = 'secret'\npassword_env = 'VAR'",
        "password = 'secret'\npassword_file = 'file'",
        "password_env = 'VAR'\npassword_file = 'file'",
        "password = ''\npassword_env = 'VAR'",
    ] {
        for config in [client(fields, ""), client("", fields)] {
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("only one"));
            assert!(!error.contains("secret"));
        }
    }
    for invalid in [
        "password_env = ''",
        "password_env = 'A=B'",
        "password_file = ' '",
        "password = ''",
    ] {
        assert!(client(invalid, "").prepare().is_err());
    }
    let long = format!("password = '{}'", "界".repeat(25));
    assert!(client(&long, "").prepare().is_err());
    client("", &long).prepare().unwrap();
}

#[test]
fn password_files_are_relative_to_the_config_and_never_inlined() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(GeneratedIdentity::generate().unwrap().peer_id);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("client.toml");
    let secret = dir.join("pin");
    client("password_file = 'pin'", "password_file = 'pin'")
        .save(&path)
        .unwrap();
    let mut config = Config::load(&path).unwrap();
    config.ensure_identity().unwrap();
    config.save(&path).unwrap();
    assert!(config.prepare().is_err());
    for ending in ["", "\n", "\r\n"] {
        fs::write(&secret, format!("  file-secret  {ending}")).unwrap();
        config.prepare().unwrap();
        assert_eq!(config.client.password.as_str(), "  file-secret  ");
        assert_eq!(
            config.client.services[0].password.as_str(),
            "  file-secret  "
        );
        config.save(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved
                .lines()
                .filter(|line| line.starts_with("password_file = "))
                .count(),
            2
        );
        assert!(!saved.contains("file-secret"));
        assert!(!format!("{config:?}").contains("file-secret"));
    }
    for invalid in [
        b"".to_vec(),
        b"\r\n".to_vec(),
        b"file-secret\nextra".to_vec(),
        vec![0xff],
        vec![b'x'; 4097],
    ] {
        fs::write(&secret, invalid).unwrap();
        let error = config.prepare().unwrap_err().to_string();
        assert!(!error.contains("file-secret"));
    }
    fs::remove_file(secret).unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn resolve_environment_at_startup() {
    // Isolate the environment without mutating the multithreaded test process.
    if std::env::var_os("F2P_TEST_ENV_CHILD").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "resolve_environment_at_startup"])
            .env("F2P_TEST_ENV_CHILD", "1")
            .env("F2P_TEST_CONNECTION", "env-secret")
            .env("F2P_TEST_SERVICE", "env-service-secret")
            .env("F2P_TEST_EMPTY", "")
            .env_remove("F2P_TEST_MISSING")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let mut config = client(
        "password_env = 'F2P_TEST_CONNECTION'",
        "password_env = 'F2P_TEST_SERVICE'",
    );
    config.prepare().unwrap();
    assert_eq!(config.client.password.as_str(), "env-secret");
    assert_eq!(
        config.client.services[0].password.as_str(),
        "env-service-secret"
    );
    let saved = config.to_toml().unwrap();
    assert_eq!(
        saved
            .lines()
            .filter(|line| line.starts_with("password_env = "))
            .count(),
        2
    );
    for secret in ["env-secret", "env-service-secret"] {
        assert!(!saved.contains(secret));
        assert!(!format!("{config:?}").contains(secret));
    }
    let mut server = Config::from_toml(
        r#"
        is_server = true
        [[server.services]]
        name = "example"
        target = "127.0.0.1:22"
        protocol = ["tcp"]
        enabled = true
        password_env = "F2P_TEST_SERVICE"
    "#,
    )
    .unwrap();
    server.prepare().unwrap();
    assert_eq!(
        server.server.services[0].password.as_str(),
        "env-service-secret"
    );
    assert!(!server.to_toml().unwrap().contains("env-service-secret"));
    for name in ["F2P_TEST_MISSING", "F2P_TEST_EMPTY"] {
        let field = format!("password_env = '{name}'");
        assert!(client(&field, "").prepare().is_err());
        assert!(client("", &field).prepare().is_err());
        server.server.services[0].password_env = Some(name.into());
        assert!(server.prepare().is_err());
    }
    server.server.services[0].enabled = false;
    server.prepare().unwrap();
}
