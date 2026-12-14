use std::{fs, path::Path, process::Command};

fn assert_rejected_unchanged(case: &str, text: &str, expected: &str) {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{case}-{}.toml", std::process::id()));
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
