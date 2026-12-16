//! f2p command-line entry point.

mod logging;
mod password;
mod terminal;
mod wizard;

use std::{
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use f2p_config::{
    ClientConfig, CommonConfig, Config, GeneratedIdentity, IdentityConfig, LocalServiceConfig,
    Password, ServerConfig, ServiceConfig, host_port_error, service_name_error,
};
use f2p_core::{Client, ClientOptions, PasswordPrompt, PreparedConfig, Server};
use f2p_net::Node;
use zeroize::{Zeroize, Zeroizing};

const DHT_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const DHT_WAIT_INTERVAL: Duration = Duration::from_millis(200);
const DHT_READY_PEERS: usize = 5;
const LISTEN_WAIT: Duration = Duration::from_secs(3);
const LISTEN_POLL: Duration = Duration::from_millis(100);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const SHUTDOWN_FALLBACK: Duration = Duration::from_secs(3);

#[derive(Debug, Parser)]
#[command(
    name = "f2p",
    version,
    about = "Forward TCP and UDP services over a peer-to-peer connection",
    after_help = "Examples:\n  f2p              # Run with config.toml\n  f2p server.toml  # Run with server.toml"
)]
struct Args {
    /// Configuration file.
    #[arg(
        short = 'c',
        long = "config",
        value_name = "FILE",
        default_value = "config.toml"
    )]
    config: PathBuf,

    /// Change the server password and exit.
    #[arg(long = "change-pwd")]
    change_password: bool,

    /// Regenerate the server identity key pair and exit.
    #[arg(short = 'r', long = "regenerate-id")]
    regenerate_identity: bool,

    /// Generate a configuration interactively, overwriting an existing file
    /// after confirmation.
    #[arg(short = 'g', long = "generate")]
    generate: bool,

    /// Configuration file (alternative to --config).
    #[arg(value_name = "CONFIG_FILE")]
    file: Option<PathBuf>,
}

struct TaskGuard(tokio::task::JoinHandle<()>);

impl TaskGuard {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(handle)
    }

    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ShutdownSignal {
    reason: tokio::sync::watch::Receiver<Option<&'static str>>,
}

impl ShutdownSignal {
    fn spawn() -> Self {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            let reason = wait_for_os_signal().await;
            password::request_cancel();
            let _ = sender.send(Some(reason));
            std::thread::spawn(|| {
                std::thread::sleep(SHUTDOWN_FALLBACK);
                std::process::exit(0);
            });
        });
        Self { reason: receiver }
    }

    async fn wait(&mut self) -> &'static str {
        loop {
            {
                let reason = self.reason.borrow();
                if let Some(reason) = *reason {
                    return reason;
                }
            }
            if self.reason.changed().await.is_err() {
                return "shutdown signal received";
            }
        }
    }
}

async fn run_shutdown(cleanup: impl std::future::Future<Output = ()>) {
    if tokio::time::timeout(SHUTDOWN_GRACE, cleanup).await.is_err() {
        tracing::warn!("graceful shutdown timed out");
    }
}

async fn wait_for_os_signal() -> &'static str {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        match terminate.as_mut() {
            Some(terminate) => tokio::select! {
                _ = tokio::signal::ctrl_c() => "user interrupt (Ctrl+C)",
                _ = terminate.recv() => "termination signal (SIGTERM)",
            },
            None => {
                let _ = tokio::signal::ctrl_c().await;
                "user interrupt (Ctrl+C)"
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "user interrupt (Ctrl+C)"
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let path = args.file.unwrap_or_else(|| args.config.clone());
    let exists = path.exists();

    if args.generate || (!args.change_password && !args.regenerate_identity && !exists) {
        if args.generate && exists && !ask_yes_no("Configuration exists. Overwrite it? (y/n): ")? {
            println!("Configuration left unchanged.");
            return Ok(());
        }
        if !args.generate && (!io::stdin().is_terminal() || !io::stdout().is_terminal()) {
            bail!(
                "configuration file {} not found; run `f2p -g -c {}` in a terminal to create it",
                path.display(),
                path.display()
            );
        }
        println!("Generating new configuration...");
        let created_service = generate(&path)?;
        println!("Configuration generated: {}\n", path.display());
        println!("Setup complete! Run the program again to start.");
        match created_service {
            Some(name) => println!(
                "Service '{}' is enabled on this side. Create the same service on the other end, then run f2p again.",
                logging::escape_controls(&name)
            ),
            None => println!(
                "No service is enabled yet. Enable the same service on both ends, then run f2p again."
            ),
        }
        return Ok(());
    }

    let mut config =
        Config::load(&path).with_context(|| format!("could not load {}", path.display()))?;
    logging::init(config.common.effective_log_level());
    for key in &config.removed_keys {
        tracing::warn!(
            key = %key,
            "common.protocol is no longer supported and is ignored; the wire protocol is built into the program"
        );
    }
    for key in &config.unknown_keys {
        tracing::warn!(key = %key, "ignoring an unknown configuration key");
    }

    if args.change_password {
        return change_password(&mut config, &path);
    }
    if args.regenerate_identity {
        return regenerate_identity(&mut config, &path);
    }

    let missing_identity = config.identity.private_key.is_empty();
    let prepared = PreparedConfig::new(config)
        .with_context(|| format!("invalid configuration in {}", path.display()))?;
    let config = prepared.config();
    let server_addrs = if config.is_server {
        None
    } else {
        #[cfg(debug_assertions)]
        let forced_relay = forced_test_relay(&config.client.server_id)?;
        #[cfg(not(debug_assertions))]
        let forced_relay: Option<f2p_net::Multiaddr> = None;
        if let Some(address) = forced_relay {
            Some(vec![address])
        } else if config.client.server_addrs.is_empty() {
            None
        } else {
            let mut parsed = Vec::with_capacity(config.client.server_addrs.len());
            for address in &config.client.server_addrs {
                parsed.push(address.parse::<f2p_net::Multiaddr>().with_context(|| {
                    format!(
                        "invalid client.server_addrs entry in {}: {address}",
                        path.display()
                    )
                })?);
            }
            Some(parsed)
        }
    };
    if missing_identity {
        config
            .save(&path)
            .with_context(|| format!("failed to save configuration to {}", path.display()))?;
        tracing::info!(path = %path.display(), "Generated and saved a new identity");
    }
    tracing::info!(path = %path.display(), "Loaded configuration");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(run(prepared, server_addrs));
    // Graceful shutdown already finished inside `run`. Background workers may
    // still be parked in uncancellable third-party blocking calls such as UPnP
    // gateway discovery; do not let Runtime::drop wait for them.
    runtime.shutdown_background();
    outcome
}

async fn run(
    prepared: PreparedConfig,
    server_addrs: Option<Vec<f2p_net::Multiaddr>>,
) -> Result<()> {
    let config = prepared.config();
    let is_server = config.is_server;
    let configured_listen = !f2p_net::usable_listen_addrs(&config.common.listen)
        .0
        .is_empty();
    let server_summary = if is_server {
        let peer = config
            .identity
            .peer_id
            .parse::<f2p_net::PeerId>()
            .map_err(|error| anyhow!("invalid identity peer id: {error}"))?;
        Some(server_ready_summary(config, &peer))
    } else {
        None
    };
    let mut shutdown = ShutdownSignal::spawn();
    tokio::task::yield_now().await;
    if is_server {
        tracing::info!("Starting F2P Server");
        let server = tokio::select! {
            biased;
            reason = shutdown.wait() => {
                tracing::info!(reason = %reason, "Stopping server");
                return Ok(());
            }
            result = Server::start_prepared(prepared, Default::default()) => result?,
        };
        let node = server.node().clone();
        tracing::info!(id = %f2p_net::short_peer_id(&node.peer_id()), "Server created");
        let token = server.cancel_token();
        let mut task = tokio::spawn(server.run());
        let startup = async {
            let addresses = wait_for_listen_addrs(&node).await?;
            if configured_listen && addresses.is_empty() {
                anyhow::bail!("no configured listen address could be bound");
            }
            if !addresses.is_empty() {
                tracing::info!(
                    addresses = ?f2p_net::short_multiaddrs(&addresses),
                    "Server listening on"
                );
            }
            wait_for_dht_routing_table(&node).await;
            Ok::<(), anyhow::Error>(())
        };
        let startup_result = tokio::select! {
            biased;
            reason = shutdown.wait() => {
                tracing::info!(reason = %reason, "Stopping server");
                token.cancel();
                run_shutdown(async {
                    let _ = task.await;
                    node.close().await;
                })
                .await;
                return Ok(());
            }
            result = startup => result,
        };
        if let Err(error) = startup_result {
            token.cancel();
            run_shutdown(async {
                let _ = task.await;
                node.close().await;
            })
            .await;
            return Err(error);
        }
        let relay_task = TaskGuard::new(spawn_relay_watcher(node.clone()));
        if let Some(summary) = &server_summary {
            logging::write_status(summary);
        }

        tokio::select! {
            biased;
            reason = shutdown.wait() => {
                relay_task.abort();
                tracing::info!(reason = %reason, "Stopping server");
                token.cancel();
                run_shutdown(async {
                    let _ = task.await;
                    node.close().await;
                })
                .await;
            }
            result = &mut task => {
                let outcome = result.context("server task failed")?;
                node.close().await;
                match outcome {
                    Ok(()) => {}
                    Err(error) => return Err(anyhow!("Server error: {error}")),
                }
            }
        }
        Ok(())
    } else {
        tracing::info!("Starting P2P Forward Client");
        let prompt: PasswordPrompt = Arc::new(|| {
            loop {
                match password::read_password("Enter server password: ") {
                    Ok(password::PasswordInput::Value(password)) => return Ok(Some(password)),
                    Ok(password::PasswordInput::Cancelled) => return Ok(None),
                    Err(error)
                        if error.kind() == io::ErrorKind::InvalidInput
                            && io::stdin().is_terminal() =>
                    {
                        println!("{error}");
                    }
                    Err(error) => return Err(error),
                }
            }
        });
        let ready: f2p_core::ClientReadyCallback = Arc::new(|config: &Config| {
            print_client_ready(config);
        });
        let wait_for_dht = server_addrs.is_none();
        let options = ClientOptions {
            password: None,
            password_prompt: Some(prompt),
            server_addrs,
            host: Default::default(),
            on_ready: Some(ready),
        };
        let client = tokio::select! {
            biased;
            reason = shutdown.wait() => {
                tracing::info!(reason = %reason, "Stopping client");
                return Ok(());
            }
            result = Client::start_prepared(prepared, options) => result?,
        };
        let node = client.node().clone();
        tracing::info!(id = %f2p_net::short_peer_id(&node.peer_id()), "Client created");
        if wait_for_dht {
            tokio::select! {
                biased;
                reason = shutdown.wait() => {
                    tracing::info!(reason = %reason, "Stopping client");
                    run_shutdown(node.close()).await;
                    return Ok(());
                }
                _ = wait_for_dht_routing_table(&node) => {}
            }
        }
        let token = client.cancel_token();
        let mut task = tokio::spawn(client.run());
        tokio::select! {
            biased;
            reason = shutdown.wait() => {
                token.cancel();
                logging::wait_for_output();
                tracing::info!(reason = %reason, "Stopping client");
                run_shutdown(async {
                    let _ = task.await;
                    node.close().await;
                })
                .await;
            }
            result = &mut task => {
                let outcome = result.context("client task failed")?;
                match outcome {
                    Ok(()) => node.close().await,
                    Err(f2p_core::Error::PasswordCancelled) => {
                        tracing::info!(reason = "password input cancelled", "Stopping client");
                        run_shutdown(node.close()).await;
                    }
                    Err(error) => {
                        node.close().await;
                        return Err(anyhow!("Client error: {error}"));
                    }
                }
            }
        }
        Ok(())
    }
}

async fn wait_for_listen_addrs(node: &Node) -> Result<Vec<f2p_net::Multiaddr>> {
    let deadline = tokio::time::Instant::now() + LISTEN_WAIT;
    let mut addresses = node.listen_addrs().await?;
    while addresses.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(LISTEN_POLL).await;
        addresses = node.listen_addrs().await?;
    }
    Ok(addresses)
}

fn routing_table_ready(peers: usize) -> bool {
    peers >= DHT_READY_PEERS
}

#[cfg(debug_assertions)]
fn forced_test_relay(server_id: &str) -> Result<Option<f2p_net::Multiaddr>> {
    if !std::env::var("F2P_TEST_FORCE_RELAY").is_ok_and(|value| value == "1") {
        return Ok(None);
    }
    let raw = std::env::var("F2P_TEST_CIRCUIT_ADDR")
        .context("F2P_TEST_FORCE_RELAY requires F2P_TEST_CIRCUIT_ADDR")?;
    let address = parse_test_circuit_addr(&raw, server_id)?;
    tracing::info!(
        address = %f2p_net::short_multiaddr(&address),
        "F2P_TEST_FORCE_RELAY: using circuit addr only"
    );
    Ok(Some(address))
}

#[cfg(any(debug_assertions, test))]
fn parse_test_circuit_addr(raw: &str, server_id: &str) -> Result<f2p_net::Multiaddr> {
    let address = raw.parse::<f2p_net::Multiaddr>().map_err(|_| {
        anyhow!(
            "invalid F2P_TEST_CIRCUIT_ADDR: {}",
            logging::escape_controls(raw)
        )
    })?;
    let expected = server_id
        .parse::<f2p_net::PeerId>()
        .map_err(|error| anyhow!("invalid configured server id: {error}"))?;
    let mut after_circuit = false;
    for protocol in address.iter() {
        match protocol {
            f2p_net::Protocol::P2pCircuit => after_circuit = true,
            f2p_net::Protocol::P2p(peer) if after_circuit && peer != expected => {
                return Err(anyhow!(
                    "F2P_TEST_CIRCUIT_ADDR target peer does not match client.server_id"
                ));
            }
            _ => {}
        }
    }
    if !after_circuit {
        return Err(anyhow!("F2P_TEST_CIRCUIT_ADDR must contain /p2p-circuit"));
    }
    Ok(address)
}

async fn wait_for_dht_routing_table(node: &Node) {
    tracing::info!("Bootstrapping DHT");
    tracing::info!("Waiting for DHT routing table");
    let deadline = tokio::time::Instant::now() + DHT_WAIT_TIMEOUT;
    loop {
        match node.routing_table_peers().await {
            Ok(peers) if routing_table_ready(peers.len()) => {
                tracing::info!(peers = peers.len(), "DHT routing table ready");
                return;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "could not read the DHT routing table");
                return;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::info!("Timeout waiting for DHT routing table, continuing");
            return;
        }
        tokio::time::sleep(DHT_WAIT_INTERVAL).await;
    }
}

fn spawn_relay_watcher(node: Node) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let listen = node.listen_addrs().await.unwrap_or_default();
            let host = node.host_addrs().await.unwrap_or_default();
            if let Some(address) = listen
                .iter()
                .chain(host.iter())
                .find(|address| address.to_string().contains("p2p-circuit"))
            {
                let address = f2p_net::short_multiaddr(address);
                tracing::info!(%address, "Relay circuit reserved");
                return;
            }
        }
    })
}

fn server_ready_summary(config: &Config, peer_id: &f2p_net::PeerId) -> String {
    let border = "=".repeat(60);
    let mut out = String::new();
    let _ = writeln!(out, "\n{border}");
    let _ = writeln!(out, "F2P Server Ready!");
    let _ = writeln!(out, "{border}");
    let _ = writeln!(
        out,
        "Node ID: {} (Read full from your config file)",
        f2p_net::short_peer_id(peer_id)
    );
    let _ = writeln!(
        out,
        "Password Required: {}",
        !config.server.password_hash.is_empty()
    );
    let _ = writeln!(out, "\nAvailable Services:");
    for service in &config.server.services {
        let status = if service.enabled {
            "Enabled"
        } else {
            "Disabled"
        };
        let _ = writeln!(
            out,
            "   * {} - {status}",
            logging::escape_controls(&service.name)
        );
        if service.enabled {
            let _ = writeln!(
                out,
                "     ├─ Target: {}",
                logging::escape_controls(&service.target)
            );
            let _ = writeln!(
                out,
                "     └─ Protocols: {}",
                logging::escape_controls(&service.protocol.join(", "))
            );
        }
    }
    let _ = writeln!(out, "{border}\n");
    out
}

fn print_client_ready(config: &Config) {
    logging::write_status(&client_ready_summary(config));
}

fn client_ready_summary(config: &Config) -> String {
    let border = "=".repeat(60);
    let server = config
        .client
        .server_id
        .parse::<f2p_net::PeerId>()
        .map(|peer| f2p_net::short_peer_id(&peer))
        .unwrap_or_else(|_| logging::escape_controls(&config.client.server_id).into_owned());
    let mut out = String::new();
    let _ = writeln!(out, "\n{border}");
    let _ = writeln!(out, "F2P Client Ready!");
    let _ = writeln!(out, "{border}");
    let _ = writeln!(out, "Connected to Server: {server}");
    let _ = writeln!(out, "\nLocal Services:");
    for service in &config.client.services {
        let status = if service.enabled {
            "Enabled"
        } else {
            "Disabled"
        };
        let _ = writeln!(
            out,
            "   * {} - {status}",
            logging::escape_controls(&service.name)
        );
        if service.enabled {
            let _ = writeln!(
                out,
                "     ├─ Local: {}",
                logging::escape_controls(&service.local)
            );
            let _ = writeln!(
                out,
                "     └─ Protocols: {}",
                logging::escape_controls(&service.protocol.join(", "))
            );
        }
    }
    let _ = writeln!(out, "{border}\n");
    out
}

fn generate(path: &std::path::Path) -> Result<Option<String>> {
    let identity = GeneratedIdentity::generate()?;
    let node_peer_id = identity.peer_id.clone();
    let draft = match wizard::try_run(&node_peer_id)? {
        Some(draft) => draft,
        None => {
            println!("F2P Configuration Setup\n");
            line_wizard()?
        }
    };
    let wizard::SetupDraft {
        is_server,
        password_hash,
        generated_password,
        server_id,
        client_password,
        service,
    } = draft;
    let created_service = service.as_ref().map(|service| service.name.clone());

    let mut config = Config {
        is_server,
        identity: IdentityConfig {
            private_key: identity.private_key,
            peer_id: node_peer_id,
        },
        common: CommonConfig::for_generation(),
        ..Config::default()
    };

    if is_server {
        let mut server = ServerConfig::with_examples();
        if let Some(password_hash) = password_hash {
            server.password_hash = password_hash;
        }
        if let Some(service) = service {
            server.services = vec![ServiceConfig {
                name: service.name,
                target: service.address,
                password: service
                    .password
                    .map(|password| Password::from(password.as_str()))
                    .unwrap_or_default(),
                password_env: None,
                password_file: None,
                protocol: service.protocols,
                enabled: true,
                compress: None,
            }];
        }
        config.server = server;
    } else {
        let server_id = server_id.ok_or_else(|| anyhow!("missing server Peer ID"))?;
        let mut client = ClientConfig::with_examples(server_id);
        if let Some(password) = client_password {
            client.password = Password::from(password.as_str());
        }
        if let Some(service) = service {
            client.services = vec![LocalServiceConfig {
                name: service.name,
                local: service.address,
                password: service
                    .password
                    .map(|password| Password::from(password.as_str()))
                    .unwrap_or_default(),
                password_env: None,
                password_file: None,
                protocol: service.protocols,
                enabled: true,
            }];
        }
        config.client = client;
    }

    config.save(path)?;
    if config.is_server {
        if let Some(password) = &generated_password {
            println!("\nGenerated connection password: {}", password.as_str());
            println!("Give this password to clients to connect");
        }
        println!("\nServer Peer ID: {}", config.identity.peer_id);
        println!("Give this Peer ID to clients to connect");
    }
    Ok(created_service)
}

fn line_wizard() -> Result<wizard::SetupDraft> {
    let is_server = ask_yes_no("Are you setting up a server? (y/n): ")?;
    let mut password_hash = None;
    let mut server_id = None;
    let mut client_password = None;
    if is_server {
        if ask_yes_no("Do you want to set a password for authentication? (y/n): ")? {
            let Some(password) = prompt_new_password("Enter password: ", "Confirm password: ")?
            else {
                bail!("Configuration cancelled by user");
            };
            let password = Zeroizing::new(password);
            password_hash = Some(f2p_config::hash_password(&password)?);
            println!("Password set successfully");
        } else {
            println!("No password set - authentication disabled");
        }
    } else {
        server_id = Some(ask_server_peer_id()?);
        client_password = prompt_optional_connection_password()?;
        if client_password.is_none() {
            println!("Note: You will be prompted for password when connecting to the server");
        }
    }
    let service = prompt_first_service(is_server)?;
    Ok(wizard::SetupDraft {
        is_server,
        password_hash,
        generated_password: None,
        server_id,
        client_password,
        service,
    })
}

fn prompt_first_service(is_server: bool) -> Result<Option<wizard::ServiceDraft>> {
    println!("\nCreate your first service");
    let name = loop {
        print!("Service name (leave empty to skip): ");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            bail!("Configuration cancelled by user");
        }
        let value = line.trim();
        if value.is_empty() {
            return Ok(None);
        }
        if let Some(reason) = service_name_error(value) {
            println!("{reason}");
            continue;
        }
        break value.to_string();
    };
    let address = if is_server {
        ask_host_port(
            "Target address on this server [127.0.0.1:22]: ",
            "127.0.0.1:22",
        )?
    } else {
        ask_host_port("Local listen address [127.0.0.1:2222]: ", "127.0.0.1:2222")?
    };
    let protocols = ask_protocols("Protocols (tcp, udp, or both) [tcp]: ")?;
    let password = prompt_optional_service_password()?;
    Ok(Some(wizard::ServiceDraft {
        name,
        address,
        protocols,
        password,
    }))
}

fn prompt_optional_connection_password() -> Result<Option<Zeroizing<String>>> {
    let Some(password) = read_password("Connection password (optional, Enter to skip): ")? else {
        bail!("Configuration cancelled by user");
    };
    if password.is_empty() {
        return Ok(None);
    }
    Ok(Some(Zeroizing::new(password)))
}

fn prompt_optional_service_password() -> Result<Option<Zeroizing<String>>> {
    loop {
        match password::read_password_with_limit(
            "Service password (optional, Enter to skip): ",
            wizard::MAX_SERVICE_PASSWORD_CHARS,
        ) {
            Ok(password::PasswordInput::Cancelled) => bail!("Configuration cancelled by user"),
            Ok(password::PasswordInput::Value(password)) if password.is_empty() => return Ok(None),
            Ok(password::PasswordInput::Value(password)) => {
                return Ok(Some(Zeroizing::new(password)));
            }
            Err(error)
                if error.kind() == io::ErrorKind::InvalidInput && io::stdin().is_terminal() =>
            {
                println!("{error}");
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn ask_default(prompt: &str, default: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line)?;
    if read == 0 {
        bail!("Configuration cancelled by user");
    }
    let value = line.trim();
    if value.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(value.to_string())
    }
}

fn ask_host_port(prompt: &str, default: &str) -> Result<String> {
    loop {
        let value = ask_default(prompt, default)?;
        if host_port_error(&value).is_none() {
            return Ok(value);
        }
        println!("Enter an address as host:port, for example 127.0.0.1:22.");
    }
}

fn parse_protocols(input: &str) -> Option<Vec<String>> {
    let mut tcp = false;
    let mut udp = false;
    for token in input
        .to_ascii_lowercase()
        .split(|character: char| {
            character == ',' || character == '+' || character == '/' || character.is_whitespace()
        })
        .filter(|token| !token.is_empty())
    {
        match token {
            "tcp" => tcp = true,
            "udp" => udp = true,
            "both" => {
                tcp = true;
                udp = true;
            }
            _ => return None,
        }
    }
    match (tcp, udp) {
        (true, true) => Some(vec!["tcp".into(), "udp".into()]),
        (true, false) => Some(vec!["tcp".into()]),
        (false, true) => Some(vec!["udp".into()]),
        (false, false) => None,
    }
}

fn ask_protocols(prompt: &str) -> Result<Vec<String>> {
    loop {
        let value = ask_default(prompt, "tcp")?;
        match parse_protocols(&value) {
            Some(protocols) => return Ok(protocols),
            None => println!("Enter tcp, udp, or both."),
        }
    }
}

fn change_password(config: &mut Config, path: &std::path::Path) -> Result<()> {
    if !config.is_server {
        bail!("password can only be changed for server configurations");
    }
    println!("Changing server password...");
    let status = if ask_yes_no(
        "Do you want to set/update a password? (y/n, n to remove password, Ctrl+c to exit): ",
    )? {
        let Some(password) =
            prompt_new_password("Enter server password: ", "Confirm server password: ")?
        else {
            println!("Password change cancelled.");
            return Ok(());
        };
        let password = Zeroizing::new(password);
        config.server.password_hash = f2p_config::hash_password(&password)?;
        "Password updated successfully"
    } else {
        config.server.password_hash.clear();
        "Password authentication disabled"
    };
    config.save(path).context("failed to save config")?;
    println!("{status}");
    println!("Configuration saved to: {}", path.display());
    Ok(())
}

fn regenerate_identity(config: &mut Config, path: &std::path::Path) -> Result<()> {
    if !config.is_server {
        bail!("identity can only be regenerated for server configurations");
    }
    println!("WARNING: Regenerating server identity");
    println!("   This will change the server's Peer ID and make it incompatible");
    println!("   with existing clients. All clients will need the new Peer ID.");
    if !ask_yes_no("Are you sure you want to regenerate the server identity? (y/n): ")? {
        println!("Operation cancelled.");
        return Ok(());
    }
    println!("Regenerating server identity...");
    let identity = GeneratedIdentity::generate()?;
    config.identity.private_key.zeroize();
    config.identity.private_key = identity.private_key;
    config.identity.peer_id = identity.peer_id.clone();
    config.save(path).context("failed to save config")?;
    println!("Server identity regenerated successfully");
    println!("New Peer ID: {}", identity.peer_id);
    println!("   Share this new Peer ID with clients to connect.");
    println!("Configuration saved to: {}", path.display());
    Ok(())
}

fn read_password(prompt: &str) -> Result<Option<String>> {
    loop {
        match password::read_password(prompt) {
            Ok(password::PasswordInput::Value(password)) => return Ok(Some(password)),
            Ok(password::PasswordInput::Cancelled) => return Ok(None),
            Err(error)
                if error.kind() == io::ErrorKind::InvalidInput && io::stdin().is_terminal() =>
            {
                println!("{error}");
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn prompt_new_password(prompt: &str, confirmation: &str) -> Result<Option<String>> {
    loop {
        let Some(password) = read_password(prompt)? else {
            return Ok(None);
        };
        let password = Zeroizing::new(password);
        if password.is_empty() {
            println!("Password cannot be empty.");
            continue;
        }
        if password.chars().count() < f2p_config::MIN_PASSWORD_CHARS {
            println!(
                "Password must be at least {} characters.",
                f2p_config::MIN_PASSWORD_CHARS
            );
            continue;
        }
        let Some(confirmed) = read_password(confirmation)? else {
            return Ok(None);
        };
        let confirmed = Zeroizing::new(confirmed);
        if password.as_str() != confirmed.as_str() {
            println!("Passwords do not match.");
            continue;
        }
        return Ok(Some(password.as_str().to_owned()));
    }
}

fn ask(prompt: &str) -> Result<String> {
    loop {
        print!("{prompt}");
        io::stdout().flush()?;
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line)?;
        if read == 0 {
            bail!("Configuration cancelled by user");
        }
        let value = line.trim().to_string();
        if !value.is_empty() {
            return Ok(value);
        }
    }
}

fn ask_server_peer_id() -> Result<String> {
    loop {
        print!("Enter server Peer ID: ");
        io::stdout().flush()?;
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line)?;
        if read == 0 {
            bail!("Configuration cancelled by user");
        }
        let value = line.trim();
        if value.is_empty() {
            if ask_yes_no("No input provided. Do you want to cancel configuration? (y/n): ")? {
                bail!("Configuration cancelled by user");
            }
            continue;
        }
        if value.len() < 10 {
            println!("Invalid Peer ID: too short");
            continue;
        }
        if value.parse::<f2p_net::PeerId>().is_err() {
            println!("That is not a valid peer ID.");
            continue;
        }
        return Ok(value.to_owned());
    }
}

fn ask_yes_no(prompt: &str) -> Result<bool> {
    loop {
        match ask(prompt)?.to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("Please answer y or n."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short_peer(peer: &str) -> String {
        f2p_net::short_peer_id(&peer.parse().unwrap())
    }

    #[test]
    fn test_circuit_address_must_target_the_configured_server() {
        let relay = GeneratedIdentity::generate().unwrap().peer_id;
        let server = GeneratedIdentity::generate().unwrap().peer_id;
        let other = GeneratedIdentity::generate().unwrap().peer_id;
        let valid = format!("/ip4/127.0.0.1/tcp/4001/p2p/{relay}/p2p-circuit/p2p/{server}");
        assert!(parse_test_circuit_addr(&valid, &server).is_ok());
        let bare = format!("/ip4/127.0.0.1/tcp/4001/p2p/{relay}/p2p-circuit");
        assert!(parse_test_circuit_addr(&bare, &server).is_ok());
        let wrong = format!("/ip4/127.0.0.1/tcp/4001/p2p/{relay}/p2p-circuit/p2p/{other}");
        assert!(parse_test_circuit_addr(&wrong, &server).is_err());
        let plain = format!("/ip4/127.0.0.1/tcp/4001/p2p/{server}");
        assert!(parse_test_circuit_addr(&plain, &server).is_err());
        let rejected = parse_test_circuit_addr("not\nan address", &server).unwrap_err();
        assert!(!rejected.to_string().contains('\n'));
        let unknown = parse_test_circuit_addr("/bad\ntoken/tcp/1", &server).unwrap_err();
        assert!(!format!("{unknown:#}").contains('\n'));
    }

    #[test]
    fn routing_table_waits_for_five_peers() {
        assert!(!routing_table_ready(0));
        assert!(!routing_table_ready(DHT_READY_PEERS - 1));
        assert!(routing_table_ready(DHT_READY_PEERS));
        assert!(routing_table_ready(DHT_READY_PEERS + 1));
    }

    #[test]
    fn ready_summaries_show_service_state_and_short_ids() {
        let peer = GeneratedIdentity::generate().unwrap().peer_id;
        let mut server = Config {
            is_server: true,
            server: ServerConfig::with_examples(),
            common: CommonConfig::for_generation(),
            ..Config::default()
        };
        server.server.password_hash = "hash".into();
        server.server.services[0].enabled = true;
        let summary = server_ready_summary(&server, &peer.parse().unwrap());
        assert!(summary.contains("F2P Server Ready!"));
        assert!(summary.contains("Password Required: true"));
        assert!(summary.contains(&format!(
            "Node ID: {} (Read full from your config file)",
            short_peer(&peer)
        )));
        assert!(
            summary.contains(
                "   * ssh - Enabled\n     ├─ Target: 127.0.0.1:22\n     └─ Protocols: tcp"
            )
        );
        assert!(summary.contains("   * bedrock - Disabled"));
        assert!(!summary.contains(&peer));

        let mut client = Config {
            client: ClientConfig::with_examples(peer.clone()),
            common: CommonConfig::for_generation(),
            ..Config::default()
        };
        client.client.services[1].enabled = true;
        let summary = client_ready_summary(&client);
        assert!(summary.contains("F2P Client Ready!"));
        assert!(summary.contains(&format!("Connected to Server: {}", short_peer(&peer))));
        assert!(summary.contains("   * ssh - Disabled"));
        assert!(summary.contains(
            "   * bedrock - Enabled\n     ├─ Local: 127.0.0.1:19132\n     └─ Protocols: tcp, udp"
        ));
    }
}
