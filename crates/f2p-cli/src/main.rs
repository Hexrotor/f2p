//! f2p command-line entry point.

use std::{
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use f2p_config::{
    ClientConfig, CommonConfig, Config, GeneratedIdentity, IdentityConfig, ServerConfig,
};
use f2p_core::{Client, ClientOptions, PasswordPrompt, PreparedConfig, Server};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "f2p",
    version,
    about = "Forward TCP and UDP services over a peer-to-peer connection"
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

    /// Regenerate the identity key pair and exit.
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

fn main() -> Result<()> {
    let args = Args::parse();
    let path = args.file.unwrap_or_else(|| args.config.clone());
    let exists = path.exists();

    if args.generate || (!args.change_password && !args.regenerate_identity && !exists) {
        if args.generate && exists && !ask_yes_no("Configuration exists. Overwrite it? (y/n): ")? {
            println!("Configuration left unchanged.");
            return Ok(());
        }
        generate(&path)?;
        println!("Configuration generated: {}", path.display());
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
    init_logging(config.common.effective_log_level());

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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run(prepared, server_addrs))
}

async fn run(
    prepared: PreparedConfig,
    server_addrs: Option<Vec<f2p_net::Multiaddr>>,
) -> Result<()> {
    let config = prepared.config();
    if config.is_server {
        let expected_listen = !f2p_net::usable_listen_addrs(&config.common.listen)
            .0
            .is_empty();
        let server = Server::start_prepared(prepared, Default::default()).await?;
        let node = server.node();
        println!("Peer ID: {}", node.peer_id());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut addresses = node.listen_addrs().await?;
        while addresses.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            addresses = node.listen_addrs().await?;
        }
        if expected_listen && addresses.is_empty() {
            anyhow::bail!("no configured listen address could be bound");
        }
        for address in addresses {
            println!("Listening on {address}/p2p/{}", node.peer_id());
        }
        let node = server.node().clone();
        let token = server.cancel_token();
        let mut task = tokio::spawn(server.run());
        tokio::select! {
            _ = shutdown_signal() => {
                println!("Shutting down.");
                token.cancel();
                let _ = task.await;
                node.close().await;
            }
            result = &mut task => {
                result.context("server task failed")??;
                node.close().await;
            }
        }
        Ok(())
    } else {
        println!("Server peer ID: {}", config.client.server_id);
        let prompt: PasswordPrompt =
            Arc::new(|| rpassword::prompt_password("Enter server password: ").ok());
        let options = ClientOptions {
            password: None,
            password_prompt: Some(prompt),
            server_addrs,
            host: Default::default(),
        };
        let client = Client::start_prepared(prepared, options).await?;
        let node = client.node().clone();
        let token = client.cancel_token();
        let mut task = tokio::spawn(client.run());
        tokio::select! {
            _ = shutdown_signal() => {
                println!("Shutting down.");
                token.cancel();
                let _ = task.await;
                node.close().await;
            }
            result = &mut task => {
                result.context("client task failed")??;
                node.close().await;
            }
        }
        Ok(())
    }
}

fn generate(path: &std::path::Path) -> Result<()> {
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

    if is_server {
        let mut server = ServerConfig::with_examples();
        if ask_yes_no("Do you want to set a password for authentication? (y/n): ")? {
            let password = prompt_new_password()?;
            server.password_hash = f2p_config::hash_password(&password)?;
        }
        config.server = server;
    } else {
        let server_id = loop {
            let value = ask("Server peer ID: ")?;
            if value.parse::<f2p_net::PeerId>().is_ok() {
                break value;
            }
            println!("That is not a valid peer ID.");
        };
        config.client = ClientConfig::with_examples(server_id);
    }

    config.save(path)?;
    Ok(())
}

fn change_password(config: &mut Config, path: &std::path::Path) -> Result<()> {
    if !config.is_server {
        bail!("--change-pwd is only available for a server configuration");
    }
    if ask_yes_no("Set or update a server password? (n removes the password)")? {
        let password = prompt_new_password()?;
        config.server.password_hash = f2p_config::hash_password(&password)?;
        config.save(path)?;
        println!("Server password updated.");
    } else {
        config.server.password_hash.clear();
        config.save(path)?;
        println!("Password authentication disabled.");
    }
    Ok(())
}

fn regenerate_identity(config: &mut Config, path: &std::path::Path) -> Result<()> {
    let identity = GeneratedIdentity::generate()?;
    config.identity.private_key = identity.private_key;
    config.identity.peer_id = identity.peer_id.clone();
    config.save(path)?;
    println!("New peer ID: {}", identity.peer_id);
    if config.is_server {
        println!("Update client.server_id on each client to use the new peer ID.");
    }
    Ok(())
}

fn prompt_new_password() -> Result<String> {
    let password = rpassword::prompt_password("Enter password: ")?;
    if password.is_empty() {
        bail!("password cannot be empty; answer n to remove authentication");
    }
    let confirmation = rpassword::prompt_password("Confirm password: ")?;
    if password != confirmation {
        bail!("passwords do not match");
    }
    Ok(password)
}

fn ask(prompt: &str) -> Result<String> {
    loop {
        print!("{prompt}");
        io::stdout().flush()?;
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line)?;
        if read == 0 {
            bail!("unexpected end of input");
        }
        let value = line.trim().to_string();
        if !value.is_empty() {
            return Ok(value);
        }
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

fn init_logging(level: &str) {
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
