use f2p_config::{CommonConfig, Config, GeneratedIdentity};

fn examples(readme: &str, private_key: &str, peer_id: &str) -> Vec<Config> {
    readme
        .split("```toml")
        .skip(1)
        .map(|block| {
            let (text, _) = block.split_once("```").expect("unclosed TOML example");
            // The loader fills in missing zstd settings. The examples must show them.
            let raw: toml::Value = toml::from_str(text).unwrap();
            for key in ["zstd_level", "zstd_min_size_b", "zstd_chunk_size_kb"] {
                assert!(raw["common"].get(key).is_some(), "missing common.{key}");
            }
            assert_eq!(raw["identity"]["private_key"].as_str(), Some("..."));
            assert_eq!(raw["identity"]["peer_id"].as_str(), Some("..."));
            let text = text
                .replace(
                    "private_key = \"...\"",
                    &format!("private_key = \"{private_key}\""),
                )
                .replace("peer_id = \"...\"", &format!("peer_id = \"{peer_id}\""));
            let config = Config::from_toml(&text).unwrap();
            assert!(config.unknown_keys.is_empty());
            let mut expected = CommonConfig::for_generation();
            expected.stun_servers = vec![
                "stun.l.google.com:19302".into(),
                "stun.cloudflare.com:3478".into(),
            ];
            assert_eq!(config.common, expected);
            config
        })
        .collect()
}

#[test]
fn readmes_describe_the_same_working_pair() {
    let identity = GeneratedIdentity::generate().unwrap();
    let mut configs = examples(
        include_str!("../../../README.md"),
        &identity.private_key,
        &identity.peer_id,
    );
    assert_eq!(
        configs,
        examples(
            include_str!("../../../README_zh-cn.md"),
            &identity.private_key,
            &identity.peer_id
        )
    );
    let [server, client] = configs.as_mut_slice() else {
        panic!("expected one server and one client configuration");
    };
    assert!(server.is_server && !client.is_server);
    server.prepare().unwrap();
    assert_eq!(client.client.server_id, "<server-peer-id>");
    client.client.server_id.clone_from(&server.identity.peer_id);
    client.prepare().unwrap();

    let services = &server.server.services;
    assert_eq!(services.len(), 2);
    assert_eq!(client.client.services.len(), services.len());
    for local in &client.client.services {
        let remote = services.iter().find(|s| s.name == local.name).unwrap();
        assert!(local.enabled && remote.enabled);
        assert_eq!(local.protocol, remote.protocol);
        assert_eq!(local.password, remote.password);
    }
    let game = services.iter().find(|s| s.name == "bedrock").unwrap();
    assert_eq!(game.protocol, ["tcp", "udp"]);
    assert!(!game.password.is_empty());
    assert!(server.server.compress);
    assert_eq!(game.compress, None);
    let ssh = services.iter().find(|s| s.name == "ssh").unwrap();
    assert_eq!(ssh.compress, Some(false));
}
