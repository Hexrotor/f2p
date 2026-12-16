use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use f2p_config::{
    ClientConfig, CommonConfig, Config, GeneratedIdentity, IdentityConfig, ServerConfig,
    ServiceConfig, hash_password,
};

fn temp_path(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{name}-{}-{}.toml",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn run_cli(path: &Path, extra: &[&str], input: &str) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_f2p"));
    command
        .env_remove("RUST_LOG")
        .arg("-c")
        .arg(path)
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

fn server_config(
    password_hash: String,
    listen: Vec<String>,
    log_level: &str,
    stun: Vec<String>,
) -> Config {
    let identity = GeneratedIdentity::generate().unwrap();
    Config {
        is_server: true,
        identity: IdentityConfig {
            private_key: identity.private_key,
            peer_id: identity.peer_id,
        },
        server: ServerConfig {
            password_hash,
            compress: true,
            services: vec![ServiceConfig {
                name: "ssh".into(),
                target: "127.0.0.1:22".into(),
                password: Default::default(),
                password_env: None,
                password_file: None,
                protocol: vec!["tcp".into()],
                enabled: false,
                compress: None,
            }],
        },
        common: CommonConfig {
            listen,
            log_level: log_level.into(),
            stun_servers: stun,
            ..CommonConfig::for_generation()
        },
        ..Config::default()
    }
}

fn client_config(server_id: &str) -> Config {
    let identity = GeneratedIdentity::generate().unwrap();
    Config {
        is_server: false,
        identity: IdentityConfig {
            private_key: identity.private_key,
            peer_id: identity.peer_id,
        },
        client: ClientConfig::with_examples(server_id),
        common: CommonConfig::for_generation(),
        ..Config::default()
    }
}

fn assert_rejected_unchanged(case: &str, text: &str, expected: &str) {
    let path = temp_path(case);
    fs::write(&path, text).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_f2p"))
        .env_remove("F2P_TEST_MISSING_PASSWORD")
        .arg("-c")
        .arg(&path)
        .output()
        .unwrap();
    let contents = fs::read_to_string(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains(expected), "{error}");
    assert_eq!(contents, text);
}

#[test]
fn invalid_first_run_does_not_rewrite_the_users_file() {
    assert_rejected_unchanged(
        "peer-id",
        "# keep my example\n[client]\nserver_id = '<server-peer-id>'\n",
        "invalid peer id",
    );
}

fn client_with(setting: &str) -> String {
    let peer = f2p_config::GeneratedIdentity::generate().unwrap().peer_id;
    format!(
        "# keep my example\n[client]\nserver_id = '{peer}'\n{setting}\n\
         [[client.services]]\nname = 'echo'\nlocal = '127.0.0.1:9000'\nprotocol = ['tcp']\nenabled = true\n"
    )
}

#[test]
fn invalid_static_address_preserves_first_run_file() {
    assert_rejected_unchanged(
        "address",
        &client_with("server_addrs = ['not-a-multiaddr']"),
        "invalid client.server_addrs",
    );
}

#[test]
fn missing_connection_password_preserves_first_run_file() {
    assert_rejected_unchanged(
        "connection-password",
        &client_with("password_env = 'F2P_TEST_MISSING_PASSWORD'"),
        "password_env variable",
    );
}

#[test]
fn missing_service_password_preserves_first_run_file() {
    assert_rejected_unchanged(
        "service-password",
        "# keep my example\nis_server = true\n[[server.services]]\nname = 'echo'\n\
         target = '127.0.0.1:9000'\nprotocol = ['tcp']\nenabled = true\n\
         password_file = 'missing-password-dir/password.txt'\n",
        "could not read password_file",
    );
}

#[test]
fn generation_prints_server_peer_id_and_password_status() {
    let path = temp_path("generate-server");
    let output = run_cli(&path, &["-g"], "y\nn\n\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Generating new configuration..."));
    assert!(stdout.contains("F2P Configuration Setup"));
    assert!(stdout.contains("No password set - authentication disabled"));
    assert!(stdout.contains("Give this Peer ID to clients to connect"));
    assert!(stdout.contains("Configuration generated: "));
    assert!(stdout.contains("Setup complete! Run the program again to start."));
    assert!(stdout.contains("Create your first service"));
    assert!(stdout.contains("No service is enabled yet"));
    assert!(!stdout.contains("is enabled on this side"));

    let config = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(config.is_server);
    assert!(stdout.contains(&format!("Server Peer ID: {}", config.identity.peer_id)));
    assert!(config.server.password_hash.is_empty());
    assert!(config.identity.private_key.len() > 20);
    assert_eq!(config.server.services.len(), 2);
    assert!(
        config
            .server
            .services
            .iter()
            .all(|service| !service.enabled)
    );
}

#[test]
fn generation_creates_first_server_service() {
    let path = temp_path("generate-server-service");
    let output = run_cli(&path, &["-g"], "y\nn\nssh\n127.0.0.1:2222\nboth\n\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Service 'ssh' is enabled on this side"));
    assert!(!stdout.contains("No service is enabled yet"));
    let config = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(config.server.services.len(), 1);
    let service = &config.server.services[0];
    assert_eq!(service.name, "ssh");
    assert_eq!(service.target, "127.0.0.1:2222");
    assert_eq!(service.protocol, ["tcp", "udp"]);
    assert!(service.enabled);
}

#[test]
fn generation_password_reads_piped_stdin() {
    let path = temp_path("generate-password");
    let output = run_cli(&path, &["-g"], "y\ny\nsecret12\nsecret12\n\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Password set successfully"));
    let config = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(config.server_password_matches("secret12"));
    assert!(!config.server_password_matches("wrong"));

    let path = temp_path("generate-password-too-long");
    let long = "x".repeat(73);
    let output = run_cli(&path, &["-g"], &format!("y\ny\n{long}\n{long}\n\n"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("password must be at most 72 characters"),
        "{stderr}"
    );
    assert!(!path.exists());
}

#[test]
fn generation_password_reprompts_after_empty_or_mismatch() {
    let path = temp_path("generate-password-retry");
    let output = run_cli(
        &path,
        &["-g"],
        "y\ny\n\nsecret12\nother1234\nsecret12\nsecret12\n\n",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Password cannot be empty."));
    assert!(stdout.contains("Passwords do not match."));
    let config = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(config.server_password_matches("secret12"));
}

#[test]
fn generation_validates_client_server_id_and_prints_note() {
    let path = temp_path("generate-client");
    let server_id = GeneratedIdentity::generate().unwrap().peer_id;
    let input = format!("n\nabc\nnot-a-peer-id\n{server_id}\n\n\n");
    let output = run_cli(&path, &["-g"], &input);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Invalid Peer ID: too short"));
    assert!(stdout.contains("That is not a valid peer ID."));
    assert!(
        stdout.contains("Note: You will be prompted for password when connecting to the server")
    );
    let config = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(!config.is_server);
    assert_eq!(config.client.server_id, server_id);
    assert!(
        config
            .client
            .services
            .iter()
            .all(|service| !service.enabled)
    );
}

#[test]
fn invalid_service_name_reports_the_configuration_path() {
    let path = temp_path("invalid-service");
    fs::write(
        &path,
        "is_server = true\n[[server.services]]\nname = '1bad'\ntarget = '127.0.0.1:22'\nprotocol = ['tcp']\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_f2p"))
        .arg("-c")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_file(&path).unwrap();
    assert!(!output.status.success());
    assert!(stderr.contains("invalid configuration in"), "{stderr}");
    assert!(
        stderr.contains("service name must start with A-Z or a-z"),
        "{stderr}"
    );
}

#[test]
fn removed_protocol_key_warns_and_is_ignored() {
    let path = temp_path("legacy-protocol");
    let config = server_config(
        String::new(),
        vec!["/ip4/127.0.0.1/tcp/0".into()],
        "info",
        vec![],
    );
    config.save(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let text = text.replacen("[common]", "[common]\nprotocol = \"f2p-forward/0.2.0\"", 1);
    fs::write(&path, text).unwrap();
    let output = run_cli(&path, &["--change-pwd"], "n\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let saved = fs::read_to_string(&path).unwrap_or_default();
    let _ = fs::remove_file(&path);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("[WARN]"), "{stdout}");
    assert!(
        stdout.contains("common.protocol is no longer supported and is ignored"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("ignoring an unknown configuration key"),
        "{stdout}"
    );
    assert!(!saved.contains("f2p-forward/0.2.0"), "{saved}");
}

#[test]
fn malformed_toml_reports_the_configuration_path() {
    let path = temp_path("malformed-toml");
    fs::write(&path, "is_server = true\n[oops").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_f2p"))
        .arg("-c")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_file(&path).unwrap();
    assert!(!output.status.success());
    assert!(stderr.contains("could not load"), "{stderr}");
    assert!(stderr.contains("invalid TOML"), "{stderr}");
}

#[test]
fn missing_config_in_non_interactive_mode_explains_how_to_create_it() {
    let path = temp_path("missing-config");
    let output = run_cli(&path, &[], "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("not found; run `f2p -g -c"), "{stderr}");
    assert!(!path.exists());
}

#[test]
fn generation_creates_first_client_service_and_rejects_bad_input() {
    let path = temp_path("generate-client-service");
    let server_id = GeneratedIdentity::generate().unwrap().peer_id;
    let input = format!("n\n{server_id}\n\nbad/name\nssh\nnope\n127.0.0.1:2222\nsctp\nudp\n\n");
    let output = run_cli(&path, &["-g"], &input);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("service name may contain only A-Z, a-z, 0-9"));
    assert!(stdout.contains("Enter an address as host:port"));
    assert!(stdout.contains("Enter tcp, udp, or both."));
    assert!(stdout.contains("Service 'ssh' is enabled on this side"));
    let config = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(config.client.services.len(), 1);
    let service = &config.client.services[0];
    assert_eq!(service.name, "ssh");
    assert_eq!(service.local, "127.0.0.1:2222");
    assert_eq!(service.protocol, ["udp"]);
    assert!(service.enabled);
}

#[test]
fn generation_stores_optional_connection_and_service_passwords() {
    let path = temp_path("generate-server-optional-passwords");
    let output = run_cli(
        &path,
        &["-g"],
        "y\nn\nssh\n127.0.0.1:2222\ntcp\nservicepass\n",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let config = Config::load(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(config.server.services[0].password.as_str(), "servicepass");

    let path = temp_path("generate-client-optional-passwords");
    let server_id = GeneratedIdentity::generate().unwrap().peer_id;
    let input = format!("n\n{server_id}\nclientpass\nssh\n127.0.0.1:2222\nudp\nservicepass\n");
    let output = run_cli(&path, &["-g"], &input);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let config = Config::load(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(config.client.password.as_str(), "clientpass");
    assert_eq!(config.client.services[0].password.as_str(), "servicepass");
}

#[test]
fn generation_reports_cancellation() {
    let path = temp_path("generate-cancel");
    let output = run_cli(&path, &["-g"], "n\n");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Configuration cancelled by user"),
        "{stderr}"
    );
    assert!(!path.exists());

    let output = run_cli(&path, &["-g"], "n\n\ny\n");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Configuration cancelled by user"),
        "{stderr}"
    );
    assert!(!path.exists());
}

#[test]
fn regenerate_requires_confirmation_and_reports_new_id() {
    let path = temp_path("regenerate");
    let config = server_config(
        String::new(),
        vec!["/ip4/127.0.0.1/tcp/0".into()],
        "info",
        vec![],
    );
    config.save(&path).unwrap();
    let before = fs::read_to_string(&path).unwrap();

    let output = run_cli(&path, &["-r"], "n\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(stdout.contains("WARNING: Regenerating server identity"));
    assert!(stdout.contains("Are you sure you want to regenerate the server identity?"));
    assert!(stdout.contains("Operation cancelled."));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    let old_peer = config.identity.peer_id.clone();
    let output = run_cli(&path, &["-r"], "y\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Regenerating server identity..."));
    assert!(stdout.contains("Server identity regenerated successfully"));
    assert!(stdout.contains("Share this new Peer ID with clients to connect."));
    assert!(stdout.contains("Configuration saved to: "));
    let new_peer = stdout
        .lines()
        .find_map(|line| line.strip_prefix("New Peer ID: "))
        .expect("new peer ID line");
    assert_ne!(new_peer, old_peer);
    let updated = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(updated.identity.peer_id, new_peer);
    assert!(updated.identity_keypair().is_ok());
}

#[test]
fn regenerate_and_password_change_reject_client_configs() {
    let path = temp_path("client-maintenance");
    let server_id = GeneratedIdentity::generate().unwrap().peer_id;
    let client = client_config(&server_id);
    client.save(&path).unwrap();
    let before = fs::read_to_string(&path).unwrap();

    let output = run_cli(&path, &["-r"], "y\n");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("identity can only be regenerated for server configurations"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    let output = run_cli(&path, &["--change-pwd"], "n\n");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("password can only be changed for server configurations"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    fs::remove_file(path).unwrap();
}

#[test]
fn change_password_disables_and_reports_save_path() {
    let path = temp_path("change-password");
    let config = server_config(
        hash_password("secret12").unwrap(),
        vec!["/ip4/127.0.0.1/tcp/0".into()],
        "info",
        vec![],
    );
    config.save(&path).unwrap();
    let output = run_cli(&path, &["--change-pwd"], "n\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Changing server password..."));
    assert!(stdout.contains("Password authentication disabled"));
    assert!(stdout.contains(&format!("Configuration saved to: {}", path.display())));
    let updated = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(updated.server.password_hash.is_empty());
}

#[test]
fn change_password_update_reads_piped_stdin() {
    let path = temp_path("change-password-update");
    let config = server_config(
        hash_password("old-secret").unwrap(),
        vec!["/ip4/127.0.0.1/tcp/0".into()],
        "info",
        vec![],
    );
    config.save(&path).unwrap();
    let output = run_cli(&path, &["--change-pwd"], "y\nnew-secret\nnew-secret\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("Password updated successfully"));
    assert!(stdout.contains(&format!("Configuration saved to: {}", path.display())));
    let updated = Config::load(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert!(updated.server_password_matches("new-secret"));
    assert!(!updated.server_password_matches("old-secret"));
}

fn assert_log_timestamp(line: &str, level: &str) {
    let closing = format!("] [{level}]");
    let end = line
        .find(&closing)
        .unwrap_or_else(|| panic!("missing level in log line: {line}"));
    assert!(line.starts_with('['), "log line lacks timestamp: {line}");
    let timestamp = &line[1..end];
    let bytes = timestamp.as_bytes();
    assert_eq!(bytes.len(), 26, "unexpected timestamp: {timestamp}");
    assert_eq!(bytes[4], b'-');
    assert_eq!(bytes[7], b'-');
    assert_eq!(bytes[10], b' ');
    assert_eq!(bytes[13], b':');
    assert_eq!(bytes[16], b':');
    assert_eq!(bytes[19], b' ');
    assert!(bytes[20] == b'+' || bytes[20] == b'-', "{timestamp}");
    assert_eq!(bytes[23], b':');
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn server_startup_prints_ready_and_filters_dependency_logs() {
    let path = temp_path("server-startup");
    let config = server_config(
        String::new(),
        vec![
            "/ip4/127.0.0.1/tcp/0".into(),
            "/ip4/127.0.0.1/udp/0/quic-v1".into(),
        ],
        "info",
        vec!["127.0.0.1:3478".into(), "127.0.0.1:3479".into()],
    );
    config.save(&path).unwrap();
    let full_peer = config.identity.peer_id.clone();

    let mut child = Command::new(env!("CARGO_BIN_EXE_f2p"))
        .env_remove("RUST_LOG")
        .arg("-c")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (line_tx, line_rx) = mpsc::channel::<String>();
    let stdout_thread = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });
    let stderr_thread = thread::spawn(move || {
        let mut text = String::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            text.push_str(&line);
            text.push('\n');
        }
        text
    });
    let mut child = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut output = String::new();
    let mut ready = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match line_rx.recv_timeout(remaining) {
            Ok(line) => {
                output.push_str(&line);
                output.push('\n');
                if line.contains("F2P Server Ready!") {
                    ready = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = child.0.kill();
    let _ = child.0.wait();
    let _ = stdout_thread.join();
    while let Ok(line) = line_rx.try_recv() {
        output.push_str(&line);
        output.push('\n');
    }
    let stderr = stderr_thread.join().unwrap_or_default();
    drop(child);
    let _ = fs::remove_file(&path);

    assert!(
        ready,
        "server did not become ready\nstdout:\n{output}\nstderr:\n{stderr}"
    );
    let loaded = output
        .lines()
        .find(|line| line.contains("Loaded configuration"))
        .expect("loaded configuration log line");
    assert_log_timestamp(loaded, "INFO");
    assert!(loaded.contains(&path.display().to_string()));
    let start = output
        .lines()
        .find(|line| line.contains("Starting F2P Server"))
        .expect("startup log line");
    assert_log_timestamp(start, "INFO");
    assert!(output.contains("Connection manager enabled (low: 20) (high: 40)"));
    assert!(output.contains("Resource manager enabled (auto-scaled limits)"));
    assert!(output.contains("Server created (id: <peer.ID "));
    assert!(output.contains("Server listening on (addresses: ["));
    for message in [
        "Bootstrapping DHT",
        "Waiting for DHT routing table",
        "DHT routing table ready",
        "Timeout waiting for DHT routing table",
    ] {
        if let Some(line) = output.lines().find(|line| line.contains(message)) {
            assert_log_timestamp(line, "INFO");
        }
    }
    assert!(
        output.contains("DHT routing table ready")
            || output.contains("Timeout waiting for DHT routing table")
    );
    let boot_index = output.find("Bootstrapping DHT").unwrap();
    let ready_index = output.find("F2P Server Ready!").unwrap();
    assert!(boot_index < ready_index);
    let dht_result = output
        .find("DHT routing table ready")
        .or_else(|| output.find("Timeout waiting for DHT routing table"))
        .unwrap();
    assert!(dht_result < ready_index);
    assert!(output.contains("F2P Server Ready!"));
    assert!(output.contains("Password Required: false"));
    assert!(output.contains("Available Services:"));
    assert!(output.contains("   * ssh - Disabled"));
    assert!(
        output.contains(&format!(
            "<peer.ID {}*{}>",
            &full_peer[..2],
            &full_peer[full_peer.len() - 6..]
        )),
        "{output}"
    );
    assert!(!output.contains(&full_peer));
    assert!(!output.contains('\u{1b}'));
    assert!(!output.contains("f2p_core"));
    assert!(!output.contains("f2p_net"));
    assert!(!output.contains("libp2p_swarm"));
    assert!(!output.contains("quinn_udp"));
}
