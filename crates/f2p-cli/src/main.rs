//! f2p command-line entry point.

mod logging;
mod password;

use std::{
    fmt::Write as _,
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use f2p_config::{
    ClientConfig, CommonConfig, Config, GeneratedIdentity, IdentityConfig, ServerConfig,
};
use f2p_core::{Client, ClientOptions, PasswordPrompt, PreparedConfig, Server};
use f2p_net::Node;
use zeroize::Zeroizing;

const DHT_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const DHT_WAIT_INTERVAL: Duration = Duration::from_millis(200);
const LISTEN_WAIT: Duration = Duration::from_secs(3);
const LISTEN_POLL: Duration = Duration::from_millis(100);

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
        println!("Generating new configuration...");
        generate(&path)?;
        println!("Configuration generated: {}\n", path.display());
        println!("Setup complete! Run the program again to start.");
        println!(
            "All examples are disabled. Set enabled = true for the same service on both ends, then run f2p again."
        );
        return Ok(());
    }

    let mut config =
        Config::load(&path).with_context(|| format!("could not load {}", path.display()))?;
    for key in &config.unknown_keys {
        eprintln!("warning: ignoring unknown configuration key: {key}");
    }
    logging::init(config.common.effective_log_level());

    if args.change_password {
        return change_password(&mut config, &path);
    }
    if args.regenerate_identity {
        return regenerate_identity(&mut config, &path);
    }

    let missing_identity = config.identity.private_key.is_empty();
    let prepared = PreparedConfig::new(config)?;
    let config = prepared.config();
    let server_addrs = if config.is_server || config.client.server_addrs.is_empty() {
        None
    } else {
        let mut parsed = Vec::with_capacity(config.client.server_addrs.len());
        for address in &config.client.server_addrs {
            parsed.push(
                address
                    .parse::<f2p_net::Multiaddr>()
                    .with_context(|| format!("invalid client.server_addrs entry: {address}"))?,
            );
        }
        Some(parsed)
    };
    if missing_identity {
        config.save(&path)?;
        println!("Generated and saved a new identity in {}", path.display());
    }
    println!("Loaded configuration from: {}", path.display());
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
        let server = Server::start_prepared(prepared, Default::default()).await?;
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
            reason = shutdown.wait() => {
                logging::status_line("");
                logging::status_line("Stopping server...");
                tracing::info!(reason = %reason, "Stopping server");
                token.cancel();
                let _ = task.await;
                node.close().await;
                return Ok(());
            }
            result = startup => result,
        };
        if let Err(error) = startup_result {
            token.cancel();
            let _ = task.await;
            node.close().await;
            return Err(error);
        }
        let relay_task = TaskGuard::new(spawn_relay_watcher(node.clone()));
        if let Some(summary) = &server_summary {
            logging::write_status(summary);
        }

        tokio::select! {
            reason = shutdown.wait() => {
                relay_task.abort();
                logging::status_line("");
                logging::status_line("Stopping server...");
                tracing::info!(reason = %reason, "Stopping server");
                token.cancel();
                let _ = task.await;
                node.close().await;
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
        logging::status_line("Starting P2P Forward Client...");
        let prompt: PasswordPrompt =
            Arc::new(
                || match password::read_password("Enter server password: ") {
                    Ok(password::PasswordInput::Value(password)) => Ok(Some(password)),
                    Ok(password::PasswordInput::Cancelled) => Ok(None),
                    Err(error) => Err(error),
                },
            );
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
        let client = Client::start_prepared(prepared, options).await?;
        let node = client.node().clone();
        tracing::info!(id = %f2p_net::short_peer_id(&node.peer_id()), "Client created");
        if wait_for_dht {
            tokio::select! {
                reason = shutdown.wait() => {
                    logging::status_line("");
                    tracing::info!(reason = %reason, "Stopping client");
                    node.close().await;
                    return Ok(());
                }
                _ = wait_for_dht_routing_table(&node) => {}
            }
        }
        let token = client.cancel_token();
        let mut task = tokio::spawn(client.run());
        tokio::select! {
            reason = shutdown.wait() => {
                token.cancel();
                let _ = task.await;
                logging::wait_for_output();
                logging::status_line("");
                tracing::info!(reason = %reason, "Stopping client");
                node.close().await;
            }
            result = &mut task => {
                let outcome = result.context("client task failed")?;
                match outcome {
                    Ok(()) => node.close().await,
                    Err(f2p_core::Error::PasswordCancelled) => {
                        logging::status_line("");
                        tracing::info!(reason = "password input cancelled", "Stopping client");
                        node.close().await;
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

async fn wait_for_dht_routing_table(node: &Node) {
    logging::status_line("Bootstrapping DHT...");
    logging::status_line("Waiting for DHT routing table...");
    let deadline = tokio::time::Instant::now() + DHT_WAIT_TIMEOUT;
    loop {
        match node.routing_table_peers().await {
            Ok(peers) if !peers.is_empty() => {
                logging::status_line(&format!("DHT routing table ready ({} peers)", peers.len()));
                return;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "could not read the DHT routing table");
                return;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            logging::status_line("Timeout waiting for DHT routing table, continuing...");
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
                logging::status_line(&format!(
                    "Relay circuit reserved: {}",
                    logging::escape_controls(&address)
                ));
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

fn generate(path: &std::path::Path) -> Result<()> {
    println!("F2P Configuration Setup\n");
    let identity = GeneratedIdentity::generate()?;
    let is_server = ask_yes_no("Are you setting up a server? (y/n): ")?;

    let mut config = Config {
        is_server,
        identity: IdentityConfig {
            private_key: identity.private_key,
            peer_id: identity.peer_id,
        },
        common: CommonConfig::for_generation(),
        ..Config::default()
    };

    let server_peer_id = if is_server {
        let mut server = ServerConfig::with_examples();
        if ask_yes_no("Do you want to set a password for authentication? (y/n): ")? {
            let Some(password) = prompt_new_password("Enter password: ", "Confirm password: ")?
            else {
                bail!("Configuration cancelled by user");
            };
            let password = Zeroizing::new(password);
            server.password_hash = f2p_config::hash_password(&password)?;
            println!("Password set successfully");
        } else {
            println!("No password set - authentication disabled");
        }
        config.server = server;
        Some(config.identity.peer_id.clone())
    } else {
        let server_id = ask_server_peer_id()?;
        config.client = ClientConfig::with_examples(server_id);
        println!("Note: You will be prompted for password when connecting to the server");
        None
    };

    config.save(path)?;
    if let Some(peer_id) = server_peer_id {
        println!("\nServer Peer ID: {peer_id}");
        println!("Give this Peer ID to clients to connect");
    }
    Ok(())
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
    match password::read_password(prompt)? {
        password::PasswordInput::Value(password) => Ok(Some(password)),
        password::PasswordInput::Cancelled => Ok(None),
    }
}

fn prompt_new_password(prompt: &str, confirmation: &str) -> Result<Option<String>> {
    let Some(password) = read_password(prompt)? else {
        return Ok(None);
    };
    let password = Zeroizing::new(password);
    if password.is_empty() {
        bail!("password cannot be empty");
    }
    let Some(confirmed) = read_password(confirmation)? else {
        return Ok(None);
    };
    let confirmed = Zeroizing::new(confirmed);
    if password.as_str() != confirmed.as_str() {
        bail!("passwords do not match");
    }
    Ok(Some(password.as_str().to_owned()))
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
