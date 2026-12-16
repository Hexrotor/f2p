//! Client role: connect, authenticate, verify services and forward local
//! listeners. A direct libp2p connection is preferred; when only a relay is
//! available the client punches a UDP path and carries the session over QUIC.

use f2p_config::{Config, LocalServiceConfig};
use f2p_proto::signal::{NatType, PortWindow};
use f2p_proto::{
    DEFAULT_TTL_MS, MessageType, UnifiedMessage, control_protocol, data_protocol,
    data_zstd_protocol, nat_protocol, read_message_limited, signaling_protocol, write_message,
};
use f2p_punch::{
    DirectEndpoint, MAX_PUNCH_DATAGRAMS, NatInfo, PUNCH_TIMEOUT, QuicConnection, STREAM_CONTROL,
    STREAM_DATA, STREAM_DATA_ZSTD, open_stream, punch_both_easy_with_budget, punch_cone_to_cone,
    punch_cone_to_sym, punch_sym_to_cone, rendezvous_port,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::TcpListener,
    sync::Semaphore,
    task::JoinHandle,
    time::{Instant, sleep},
};
use tokio_util::{compat::FuturesAsyncReadCompatExt, sync::CancellationToken};
use zeroize::Zeroizing;

use crate::{
    auth,
    control::{BoxedStream, ControlStream},
    data::DataStream,
    error::{Error, sanitized},
    heartbeat,
    holepunch::{self, SIGNAL_TIMEOUT},
    proxy::{TCP_BUFFER_SIZE, copy_bidirectional_idle},
    services,
};

const DATA_IDLE: Duration = Duration::from_secs(60);
const DIRECT_WAIT: Duration = Duration::from_secs(15);
const MAX_HOLE_PUNCH_ATTEMPTS: u32 = 3;
const MAX_INCOMPATIBLE_ATTEMPTS: u32 = 3;
const HOLE_PUNCH_RETRY_DELAY: Duration = Duration::from_secs(1);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const SERVER_SHUTDOWN_DELAY: Duration = Duration::from_secs(10);
const FIND_TIMEOUT: Duration = Duration::from_secs(120);
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
/// Matches the server's per-peer data-stream quota so excess local
/// connections wait here instead of being accepted and then reset remotely.
const MAX_LOCAL_CONNECTIONS: usize = 32;

pub type PasswordPrompt = Arc<dyn Fn() -> std::io::Result<Option<String>> + Send + Sync>;
/// Called synchronously after authentication, service verification and local
/// listener startup succeed. It runs again after each reconnect.
pub type ClientReadyCallback = Arc<dyn Fn(&Config) + Send + Sync>;

#[derive(Clone, Default)]
pub struct ClientOptions {
    /// Programmatic alternative to a password source in `[client]`.
    pub password: Option<String>,
    /// Called when the server announces a password requirement and no
    /// password is configured. `Ok(None)` cancels the attempt; `Err` reports a
    /// prompt read failure. The closure runs on a blocking task thread, so it
    /// may block while reading input.
    pub password_prompt: Option<PasswordPrompt>,
    /// Test and static-deployment override: skip the DHT lookup.
    pub server_addrs: Option<Vec<f2p_net::Multiaddr>>,
    pub host: f2p_net::HostOptions,
    /// Called synchronously on the connection-manager task after
    /// authentication, service verification and local listener startup
    /// succeed. Invoked again when a later session reconnects. It must not
    /// block or panic.
    pub on_ready: Option<ClientReadyCallback>,
}

pub struct Client {
    node: f2p_net::Node,
    config: Arc<Config>,
    server: f2p_net::PeerId,
    options: ClientOptions,
    cancel: CancellationToken,
    nat: Arc<Mutex<Option<NatInfo>>>,
    hard_scans: crate::scan_limit::ScanLimiter,
    prompted_password: Arc<Mutex<Option<Zeroizing<String>>>>,
    data_limit: Arc<Semaphore>,
}

pub(crate) type CurrentSession = Arc<Mutex<Option<Arc<Session>>>>;

enum Transport {
    Libp2p {
        node: Box<f2p_net::Node>,
        server: f2p_net::PeerId,
    },
    Direct {
        connection: Arc<QuicConnection>,
        _endpoint: Arc<DirectEndpoint>,
    },
}

struct DirectConnection {
    connection: QuicConnection,
    endpoint: Arc<DirectEndpoint>,
}

impl Client {
    pub async fn start(config: Config, options: ClientOptions) -> crate::Result<Self> {
        Self::start_prepared(crate::PreparedConfig::new(config)?, options).await
    }

    pub async fn start_prepared(
        prepared: crate::PreparedConfig,
        options: ClientOptions,
    ) -> crate::Result<Self> {
        let config = prepared.0;
        if options.password.is_some() && !config.client.password.is_empty() {
            return Err(f2p_config::Error::Invalid(
                "set the server password either in ClientOptions or in [client], not both".into(),
            )
            .into());
        }
        if options.password.as_deref().is_some_and(|password| {
            password.chars().count() > f2p_config::MAX_PASSWORD_CHARS
                || !password.chars().all(f2p_config::password_char_allowed)
        }) {
            return Err(f2p_config::Error::Invalid(
                "client password must be at most 72 printable ASCII characters".into(),
            )
            .into());
        }
        let server: f2p_net::PeerId = config
            .client
            .server_id
            .parse()
            .map_err(|error| Error::InvalidAddress(format!("{error}")))?;
        let node = f2p_net::build_with(&config, &options.host).await?;
        Ok(Self {
            node,
            config: Arc::new(config),
            server,
            options,
            cancel: CancellationToken::new(),
            nat: Arc::new(Mutex::new(None)),
            hard_scans: crate::scan_limit::ScanLimiter::new(),
            prompted_password: Arc::new(Mutex::new(None)),
            data_limit: Arc::new(Semaphore::new(MAX_LOCAL_CONNECTIONS)),
        })
    }

    fn configured_password(&self) -> Option<&str> {
        let password = &self.config.client.password;
        self.options
            .password
            .as_deref()
            .or_else(|| (!password.is_empty()).then(|| password.as_str()))
    }

    pub fn node(&self) -> &f2p_net::Node {
        &self.node
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Connects once and returns an authenticated session. The session's
    /// monitor task ends when the control stream dies.
    pub async fn connect_once(&self) -> crate::Result<Session> {
        // Network conditions can change between connection cycles.
        *self.nat.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let server_short = f2p_net::short_peer_id(&self.server);
        if !self.node.is_connected(self.server).await? {
            let info = match &self.options.server_addrs {
                Some(addrs) => {
                    tracing::info!(
                        server_id = %server_short,
                        addresses = ?f2p_net::short_multiaddrs(addrs),
                        "Using configured server addresses"
                    );
                    f2p_net::PeerInfo::new(self.server, addrs.clone())
                }
                None => {
                    tracing::info!(server_id = %server_short, "Querying");
                    match self.node.find_peer(self.server, FIND_TIMEOUT).await {
                        Ok(info) => {
                            tracing::info!(
                                peer_id = %server_short,
                                addresses = ?f2p_net::short_multiaddrs(&info.addrs),
                                "FindPeer"
                            );
                            info
                        }
                        Err(error) => {
                            tracing::error!(
                                server_id = %server_short,
                                %error,
                                "DHT find peer failed"
                            );
                            return Err(error.into());
                        }
                    }
                }
            };
            let _ = self.node.clear_backoff(self.server).await;
            self.node.connect_with_deadline(&info, DIAL_TIMEOUT).await?;
        }
        let _ = self.node.tag_peer(self.server, "f2p-server", 100).await;

        if self.node.is_relay_connection(self.server).await? {
            tracing::info!(
                "Connection is relay-only, waiting for libp2p direct connection upgrade..."
            );
            let direct_wait = wait_for_direct(&self.node, self.server, DIRECT_WAIT);
            tokio::pin!(direct_wait);
            let mut direct_wait_done = false;
            let mut nat_probe = Box::pin(self.detect_nat());
            let mut nat_probe_pending = true;
            let mut server_nat_probe = Box::pin(self.query_server_nat());
            let mut server_nat_pending = true;
            let mut direct_ready = false;
            loop {
                tokio::select! {
                    biased;
                    ready = &mut direct_wait => {
                        direct_wait_done = true;
                        if ready {
                            direct_ready = true;
                        } else {
                            tracing::info!(
                                "Direct connection upgrade timed out; attempting custom hole punch"
                            );
                        }
                        break;
                    }
                    result = &mut nat_probe, if nat_probe_pending => {
                        nat_probe_pending = false;
                        match result {
                            Ok(info) if info.nat_type.is_symmetric() => {
                                tracing::info!(
                                    nat = ?info.nat_type,
                                    "Symmetric NAT detected; skipping libp2p DCUtR wait"
                                );
                                break;
                            }
                            Ok(_) => {}
                            Err(error) => {
                                tracing::debug!(%error, "NAT detection failed during DCUtR wait");
                            }
                        }
                    }
                    result = &mut server_nat_probe, if server_nat_pending => {
                        server_nat_pending = false;
                        match result {
                            Some(nat) if nat.is_symmetric() => {
                                tracing::info!(
                                    nat = ?nat,
                                    "Server NAT is symmetric; skipping libp2p DCUtR wait"
                                );
                                break;
                            }
                            Some(nat) => {
                                tracing::debug!(nat = ?nat, "Server NAT type");
                            }
                            None => {}
                        }
                    }
                }
            }
            if !direct_ready && nat_probe_pending {
                if direct_wait_done {
                    if let Err(error) = nat_probe.as_mut().await {
                        tracing::debug!(%error, "NAT detection failed during DCUtR wait");
                    }
                } else {
                    tokio::select! {
                        biased;
                        ready = &mut direct_wait => {
                            if ready {
                                direct_ready = true;
                            }
                        }
                        result = &mut nat_probe => {
                            if let Err(error) = result {
                                tracing::debug!(%error, "NAT detection failed during DCUtR wait");
                            }
                        }
                    }
                }
            }
            drop(nat_probe);
            drop(server_nat_probe);
            if direct_ready || self.node.is_connected(self.server).await.unwrap_or(false) {
                tracing::info!("Direct connection established via libp2p DCUtR");
                return self.connect_over_libp2p().await;
            }
            let mut last_error = None;
            for attempt in 1..=MAX_HOLE_PUNCH_ATTEMPTS {
                tracing::info!(
                    attempt,
                    max = MAX_HOLE_PUNCH_ATTEMPTS,
                    "Attempting custom hole punch"
                );
                match self.punch_and_connect().await {
                    Ok(direct) => return self.session_over_direct(direct).await,
                    Err(error) => {
                        if matches!(error, Error::IncompatibleProtocol { .. }) {
                            return Err(error);
                        }
                        tracing::warn!(attempt, %error, "Hole punch attempt failed");
                        last_error = Some(error);
                    }
                }
                if attempt < MAX_HOLE_PUNCH_ATTEMPTS {
                    tokio::time::sleep(HOLE_PUNCH_RETRY_DELAY).await;
                    if self.node.is_connected(self.server).await.unwrap_or(false) {
                        tracing::info!("Direct connection established via libp2p DCUtR");
                        return self.connect_over_libp2p().await;
                    }
                    if !self
                        .node
                        .is_relay_connection(self.server)
                        .await
                        .unwrap_or(true)
                    {
                        break;
                    }
                }
            }
            return Err(last_error
                .unwrap_or_else(|| Error::Protocol("hole punch attempts exhausted".into())));
        }

        tracing::info!("Direct connection established, using libp2p protocol");
        self.connect_over_libp2p().await
    }

    async fn connect_over_libp2p(&self) -> crate::Result<Session> {
        let protocol = control_protocol();
        let stream = self
            .node
            .new_stream_with(
                self.server,
                &protocol,
                f2p_net::RelayPolicy::Direct,
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|error| protocol_open_error(&protocol, error))?;
        let remote_addr = stream.conn_info().await.ok().flatten().map(|info| {
            let address = f2p_net::short_multiaddr(&info.remote_addr);
            let suffix = format!("/p2p/{}", f2p_net::short_peer_id(&self.server));
            match address.strip_suffix(&suffix) {
                Some(trimmed) => trimmed.to_owned(),
                None => address,
            }
        });
        let control = ControlStream::from_boxed(Box::new(stream.compat()));
        let (compression, cancel, monitor) = self.establish_control(control).await?;
        match remote_addr {
            Some(address) => tracing::info!(addr = %address, "Connected to server"),
            None => tracing::info!("Connected to server"),
        }
        Ok(Session {
            transport: Transport::Libp2p {
                node: Box::new(self.node.clone()),
                server: self.server,
            },
            server: self.server,
            compression: Arc::new(compression),
            params: crate::data::params_from_config(&self.config),
            cancel,
            monitor: tokio::sync::Mutex::new(Some(monitor)),
        })
    }

    async fn session_over_direct(&self, direct: DirectConnection) -> crate::Result<Session> {
        let stream = tokio::time::timeout(
            CONTROL_TIMEOUT,
            open_stream(&direct.connection, STREAM_CONTROL),
        )
        .await
        .map_err(|_| Error::Timeout("direct control stream"))??;
        let control = ControlStream::from_boxed(Box::new(stream));
        let (compression, cancel, monitor) = self.establish_control(control).await?;
        tracing::info!("Connected to server via direct QUIC");
        Ok(Session {
            transport: Transport::Direct {
                connection: Arc::new(direct.connection),
                _endpoint: direct.endpoint,
            },
            server: self.server,
            compression: Arc::new(compression),
            params: crate::data::params_from_config(&self.config),
            cancel,
            monitor: tokio::sync::Mutex::new(Some(monitor)),
        })
    }

    async fn establish_control(
        &self,
        mut control: ControlStream,
    ) -> crate::Result<(
        HashMap<(String, String), bool>,
        CancellationToken,
        JoinHandle<crate::Result<()>>,
    )> {
        let required = auth::client_wait_for_password(&mut control).await?;
        let password: Zeroizing<String> = if !required {
            Zeroizing::new(String::new())
        } else if let Some(configured) = self.configured_password() {
            Zeroizing::new(configured.to_owned())
        } else {
            let cached = self
                .prompted_password
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            match cached {
                Some(password) => password,
                None => {
                    let entered = match self.options.password_prompt.as_ref().cloned() {
                        Some(prompt) => {
                            match tokio::task::spawn_blocking(move || {
                                prompt().map(|password| password.map(Zeroizing::new))
                            })
                            .await
                            {
                                Ok(Ok(Some(password))) => password,
                                Ok(Ok(None)) => return Err(Error::PasswordCancelled),
                                Ok(Err(error)) => {
                                    return Err(Error::PasswordRead(error.to_string()));
                                }
                                Err(error) => {
                                    return Err(Error::PasswordRead(format!(
                                        "password prompt task failed: {error}"
                                    )));
                                }
                            }
                        }
                        None => return Err(Error::PasswordRequired),
                    };
                    if entered.chars().count() > f2p_config::MAX_PASSWORD_CHARS
                        || !entered.chars().all(f2p_config::password_char_allowed)
                    {
                        return Err(Error::PasswordRead(format!(
                            "password must be at most {} printable ASCII characters",
                            f2p_config::MAX_PASSWORD_CHARS
                        )));
                    }
                    *self
                        .prompted_password
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(entered.clone());
                    entered
                }
            }
        };
        let authentication = auth::client_authenticate(&mut control, password.as_str()).await;
        if matches!(authentication, Err(Error::Authentication(_))) {
            *self
                .prompted_password
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        authentication?;
        tracing::info!("Client authentication successful");

        let compression =
            services::verify_services(&mut control, &self.config.client.services).await?;
        let cancel = CancellationToken::new();
        let monitor_cancel = cancel.clone();
        let server_label = f2p_net::short_peer_id(&self.server);
        let monitor = tokio::spawn(async move {
            heartbeat::run_client(&mut control, &monitor_cancel, &server_label).await
        });
        Ok((compression, cancel, monitor))
    }

    async fn punch_and_connect(&self) -> crate::Result<DirectConnection> {
        let mut my_nat = self.detect_nat().await?;
        let stun_servers = self.stun_servers();

        // A stable mapping must be measured on the socket that will punch and
        // then carry QUIC. A separate detection socket would advertise a
        // different public port on most NATs.
        let mut punch_socket = None;
        if my_nat.nat_type == NatType::Cone || my_nat.nat_type == NatType::Open {
            let (socket, mapped) = holepunch::create_socket(&stun_servers).await?;
            my_nat = holepunch::nat_info(my_nat.nat_type, mapped);
            tracing::debug!(
                public = %format!("{}:{}", my_nat.public_ip, my_nat.public_port),
                "Created punch socket"
            );
            punch_socket = Some(socket);
        }

        let mut array = None;
        let mut my_window = PortWindow::NONE;
        if my_nat.nat_type.is_easy_symmetric() {
            let incremental = my_nat.nat_type == NatType::SymmetricEasyInc;
            match holepunch::create_array(&stun_servers, incremental).await {
                Ok((created, window, public_ip)) => {
                    array = Some(created);
                    my_window = window;
                    my_nat.public_ip = public_ip;
                    if let Some(port) = rendezvous_port(window, incremental) {
                        my_nat.public_port = port;
                    }
                    tracing::info!(window = ?window, "Created punch socket array");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "could not create the punch socket array; treating NAT as hard-symmetric"
                    );
                    my_nat.nat_type = NatType::SymmetricHard;
                    my_nat.public_port = 0;
                    my_window = PortWindow::NONE;
                }
            }
        }

        let protocol = signaling_protocol();
        let signaling = self
            .node
            .new_stream_with(
                self.server,
                &protocol,
                f2p_net::RelayPolicy::Any,
                SIGNAL_TIMEOUT,
            )
            .await
            .map_err(|error| protocol_open_error(&protocol, error))?;
        let mut signaling = Box::new(signaling.compat()) as BoxedStream;
        let transaction: u32 = rand::random();
        let (reply, _ready) =
            holepunch::client_exchange(&mut signaling, my_nat, my_window, transaction).await?;
        tracing::info!(
            method = ?reply.method,
            client_nat = ?my_nat.nat_type,
            server_nat = ?reply.endpoint.nat_type,
            server_port = reply.endpoint.public_port,
            server_window = ?reply.window,
            "Signaling complete"
        );
        if !is_safe_punch_target(
            reply.endpoint.public_ip,
            self.config.common.allow_private_punch_targets,
        ) {
            return Err(Error::Protocol(
                "server returned an unsafe punch target".into(),
            ));
        }
        if reply.method == f2p_proto::signal::PunchMethod::SymToCone
            && reply.window.is_none()
            && !my_nat.nat_type.is_symmetric()
            && !self.hard_scans.allow(reply.endpoint.public_ip)
        {
            return Err(Error::Protocol(
                "too many hard-symmetric punch probes for target".into(),
            ));
        }

        let server_nat = NatInfo {
            nat_type: reply.endpoint.nat_type,
            public_ip: reply.endpoint.public_ip,
            public_port: reply.endpoint.public_port,
        };
        let server_addr = SocketAddr::new(
            IpAddr::V4(reply.endpoint.public_ip),
            reply.endpoint.public_port,
        );
        tracing::info!(
            method = ?reply.method,
            server = %server_addr,
            "Starting hole punch"
        );

        tracing::debug!(
            client_nat = ?my_nat.nat_type,
            server_nat = ?server_nat.nat_type,
            client_window = ?my_window,
            server_window = ?reply.window,
            server_addr = %server_addr,
            method = ?reply.method,
            "punch state"
        );

        let punched = match reply.method {
            f2p_proto::signal::PunchMethod::ConeToCone => {
                let socket = punch_socket
                    .take()
                    .ok_or_else(|| Error::Protocol("cone-to-cone punch without a socket".into()))?;
                punch_cone_to_cone(socket, server_addr, transaction, PUNCH_TIMEOUT).await?
            }
            f2p_proto::signal::PunchMethod::SymToCone => {
                if my_nat.nat_type.is_symmetric() {
                    let rendezvous =
                        rendezvous_port(my_window, my_nat.nat_type == NatType::SymmetricEasyInc);
                    punch_sym_to_cone(array, server_addr, transaction, PUNCH_TIMEOUT, rendezvous)
                        .await?
                } else {
                    let socket = punch_socket.take().ok_or_else(|| {
                        Error::Protocol("cone side of the punch without a socket".into())
                    })?;
                    punch_cone_to_sym(
                        socket,
                        server_addr,
                        reply.window,
                        server_nat.nat_type == NatType::SymmetricEasyInc,
                        transaction,
                        PUNCH_TIMEOUT,
                    )
                    .await?
                }
            }
            f2p_proto::signal::PunchMethod::EasySymToEasySym => {
                let array = array.ok_or_else(|| {
                    Error::Protocol("easy-symmetric punch without a socket array".into())
                })?;
                let rendezvous =
                    rendezvous_port(my_window, my_nat.nat_type == NatType::SymmetricEasyInc);
                punch_both_easy_with_budget(
                    array,
                    server_nat.public_ip,
                    server_nat.public_port,
                    server_nat.nat_type == NatType::SymmetricEasyInc,
                    reply.window,
                    transaction,
                    PUNCH_TIMEOUT,
                    rendezvous,
                    MAX_PUNCH_DATAGRAMS,
                )
                .await?
            }
            f2p_proto::signal::PunchMethod::None => {
                return Err(Error::Protocol("server chose no punch method".into()));
            }
        };

        let local = punched
            .socket
            .local_addr()
            .map(|address| address.to_string())
            .unwrap_or_else(|_| "-".into());
        tracing::info!(
            local = %local,
            remote = %punched.remote,
            "Hole punch succeeded"
        );
        let endpoint = Arc::new(DirectEndpoint::dial(punched.socket)?);
        let connection = endpoint.connect(punched.remote, reply.token).await?;
        tracing::info!("Direct QUIC connection established via hole punch");
        Ok(DirectConnection {
            connection,
            endpoint,
        })
    }

    async fn detect_nat(&self) -> crate::Result<NatInfo> {
        if let Some(info) = *self.nat.lock().unwrap_or_else(|e| e.into_inner()) {
            tracing::info!(
                nat = ?info.nat_type,
                public = %format!("{}:{}", info.public_ip, info.public_port),
                "Using cached NAT info"
            );
            return Ok(info);
        }
        tracing::info!("Detecting NAT type...");
        let info = holepunch::detect_nat(&self.config).await?;
        *self.nat.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
        tracing::info!(
            nat = ?info.nat_type,
            public = %format!("{}:{}", info.public_ip, info.public_port),
            "Client NAT detected"
        );
        Ok(info)
    }

    async fn query_server_nat(&self) -> Option<NatType> {
        let protocol = nat_protocol();
        let stream = match self
            .node
            .new_stream_with(
                self.server,
                &protocol,
                f2p_net::RelayPolicy::Any,
                holepunch::CLIENT_INFO_TIMEOUT,
            )
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                tracing::debug!(%error, "NAT query stream failed");
                return None;
            }
        };
        let mut stream = Box::new(stream.compat());
        match holepunch::client_query_nat(&mut stream).await {
            Ok(nat) => Some(nat),
            Err(error) => {
                tracing::debug!(%error, "NAT query reply failed");
                None
            }
        }
    }

    fn stun_servers(&self) -> Vec<String> {
        holepunch::stun_servers(&self.config)
    }

    /// Connects, starts the local listeners, and reconnects when the control
    /// session ends. Runs until [`Client::cancel`] is called, or returns an
    /// error for a configuration or input failure that retrying cannot fix:
    /// rejected configured credentials, service verification failure, a
    /// cancelled or unreadable password prompt, an invalid server address, a
    /// local listener that failed to bind, or a protocol mismatch that persists
    /// across retries.
    pub async fn run(self) -> crate::Result<()> {
        let current: CurrentSession = Arc::new(Mutex::new(None));
        let mut listeners: Option<Vec<JoinHandle<()>>> = None;
        let mut backoff = INITIAL_BACKOFF;
        let mut incompatible_attempts = 0u32;
        tracing::info!("Starting connection manager");
        loop {
            let mut delay = INITIAL_BACKOFF;
            if self.cancel.is_cancelled() {
                abort_listeners(&mut listeners, &self.cancel).await;
                return Ok(());
            }
            let attempt = tokio::select! {
                _ = self.cancel.cancelled() => {
                    *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    abort_listeners(&mut listeners, &self.cancel).await;
                    return Ok(());
                }
                result = self.connect_once() => result,
            };
            match attempt {
                Ok(session) => {
                    backoff = INITIAL_BACKOFF;
                    incompatible_attempts = 0;
                    let transport = session.transport_label();
                    let session = Arc::new(session);
                    *current.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.clone());
                    if listeners.is_none() {
                        match Self::start_listeners(
                            &self.config.client.services,
                            &current,
                            &self.cancel,
                            &self.data_limit,
                        )
                        .await
                        {
                            Ok(tasks) => listeners = Some(tasks),
                            Err(error) => {
                                session.cancel();
                                let _ = session.wait_closed().await;
                                return Err(error);
                            }
                        }
                    }
                    tracing::info!(transport, "Client connected successfully");
                    if let Some(on_ready) = &self.options.on_ready {
                        on_ready(self.config.as_ref());
                    }
                    tokio::select! {
                        _ = self.cancel.cancelled() => {
                            *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            session.cancel();
                            let _ = session.wait_closed().await;
                            abort_listeners(&mut listeners, &self.cancel).await;
                            return Ok(());
                        }
                        result = session.wait_closed() => {
                            match result {
                                Ok(()) => tracing::info!(
                                    "Control stream closed, restarting connection manager"
                                ),
                                Err(Error::ServerShutdown(message)) => {
                                    tracing::info!(
                                        server = %f2p_net::short_peer_id(&self.server),
                                        message = %message,
                                        "Server shutdown notification received"
                                    );
                                    tracing::info!(
                                        "Control stream disconnected due to server shutdown, waiting {}s before reconnecting",
                                        SERVER_SHUTDOWN_DELAY.as_secs()
                                    );
                                    delay = SERVER_SHUTDOWN_DELAY;
                                }
                                Err(error) => tracing::warn!(
                                    server = %f2p_net::short_peer_id(&self.server),
                                    %error,
                                    "Control stream disconnected, restarting connection manager"
                                ),
                            }
                        }
                    }
                    *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    session.cancel();
                    let _ = self.node.disconnect(self.server).await;
                }
                Err(error) => {
                    // Only interactive users can correct a rejected password on retry.
                    let rejected = matches!(&error, Error::Authentication(_))
                        && self.configured_password().is_some();
                    if matches!(&error, Error::IncompatibleProtocol { .. }) {
                        incompatible_attempts += 1;
                    } else {
                        incompatible_attempts = 0;
                    }
                    let incompatible = matches!(&error, Error::IncompatibleProtocol { .. })
                        && incompatible_attempts >= MAX_INCOMPATIBLE_ATTEMPTS;
                    let server = f2p_net::short_peer_id(&self.server);
                    if rejected
                        || incompatible
                        || matches!(
                            &error,
                            Error::Service { .. }
                                | Error::PasswordRequired
                                | Error::PasswordCancelled
                                | Error::PasswordRead(_)
                                | Error::InvalidAddress(_)
                        )
                    {
                        tracing::error!(%server, %error, "Connection failed");
                        abort_listeners(&mut listeners, &self.cancel).await;
                        return Err(error);
                    }
                    delay = if matches!(&error, Error::ServerShutdown(_)) {
                        SERVER_SHUTDOWN_DELAY
                    } else {
                        let current = backoff;
                        backoff = (backoff * 3 / 2).min(MAX_BACKOFF);
                        current
                    };
                    tracing::error!(%server, %error, "Connection failed");
                    tracing::info!(interval = ?delay, "Retrying connection");
                    tokio::select! {
                        _ = self.cancel.cancelled() => {
                            *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            abort_listeners(&mut listeners, &self.cancel).await;
                            return Ok(());
                        }
                        _ = sleep(delay) => {}
                    }
                    continue;
                }
            }
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    abort_listeners(&mut listeners, &self.cancel).await;
                    return Ok(());
                }
                _ = sleep(delay) => {}
            }
        }
    }

    async fn start_listeners(
        services: &[LocalServiceConfig],
        current: &CurrentSession,
        cancel: &CancellationToken,
        data_limit: &Arc<Semaphore>,
    ) -> crate::Result<Vec<JoinHandle<()>>> {
        let listener_cancel = cancel.child_token();
        let mut tasks = Vec::new();
        let mut bind_error = None;
        tracing::info!("Starting local services");
        for service in services {
            if !service.enabled {
                tracing::debug!(service = %service.name, "Skipping disabled local service");
                continue;
            }
            tracing::info!(
                name = %service.name,
                protocols = ?service.protocol,
                address = %service.local,
                "Starting local service"
            );
            for protocol in &service.protocol {
                if protocol == "tcp" {
                    match TcpListener::bind(&service.local).await {
                        Ok(listener) => {
                            tracing::info!(
                                service = service.name,
                                local = service.local,
                                "local TCP listener started"
                            );
                            tasks.push(spawn_tcp_listener(
                                listener,
                                service.clone(),
                                current.clone(),
                                listener_cancel.clone(),
                                data_limit.clone(),
                            ));
                        }
                        Err(error) => {
                            tracing::error!(
                                service = service.name,
                                local = service.local,
                                %error,
                                "could not bind the local TCP listener"
                            );
                            bind_error = Some(error);
                        }
                    }
                } else if protocol == "udp" {
                    match tokio::net::UdpSocket::bind(&service.local).await {
                        Ok(socket) => {
                            tracing::info!(
                                service = service.name,
                                local = service.local,
                                "local UDP listener started"
                            );
                            tasks.push(crate::udp_forward::spawn_udp_listener(
                                socket,
                                service.clone(),
                                current.clone(),
                                listener_cancel.clone(),
                                data_limit.clone(),
                            ));
                        }
                        Err(error) => {
                            tracing::error!(
                                service = service.name,
                                local = service.local,
                                %error,
                                "could not bind the local UDP listener"
                            );
                            bind_error = Some(error);
                        }
                    }
                } else {
                    tracing::error!(service = service.name, protocol, "Unsupported protocol");
                }
            }
        }
        // Listeners survive reconnects, so an empty set won't recover by itself.
        if let Some(error) = bind_error {
            stop_listeners(tasks, &listener_cancel).await;
            return Err(Error::LocalListenerBind(error));
        }
        if tasks.is_empty() {
            tracing::warn!("no client services enabled; set enabled = true to forward a service");
        }
        Ok(tasks)
    }
}

/// An authenticated control session. Opening a data stream never uses a relay.
pub struct Session {
    transport: Transport,
    server: f2p_net::PeerId,
    compression: Arc<HashMap<(String, String), bool>>,
    params: f2p_proto::zstd_frame::ZstdParams,
    cancel: CancellationToken,
    monitor: tokio::sync::Mutex<Option<JoinHandle<crate::Result<()>>>>,
}

impl Session {
    fn transport_label(&self) -> &'static str {
        match &self.transport {
            Transport::Libp2p { .. } => "libp2p",
            Transport::Direct { .. } => "direct QUIC",
        }
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Waits for the control monitor. It returns when the heartbeat fails,
    /// the server shuts down, or the session is cancelled.
    pub async fn wait_closed(&self) -> crate::Result<()> {
        // A select! branch may drop this future during shutdown. Keep the
        // handle in the session until the monitor actually finishes.
        let mut slot = self.monitor.lock().await;
        let monitor = slot
            .as_mut()
            .ok_or(Error::ControlClosed("the session monitor"))?;
        let result = monitor.await;
        slot.take();
        result.map_err(|error| Error::Protocol(format!("control task failed: {error}")))?
    }

    pub async fn open_data_stream(
        &self,
        service: &LocalServiceConfig,
        protocol: &str,
    ) -> crate::Result<DataStream> {
        // A replaced session must release its TCP/UDP permits even if the
        // remote peer stopped responding during stream negotiation.
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Error::ControlClosed("data stream setup")),
            result = self.negotiate_data_stream(service, protocol) => result,
        }
    }

    async fn negotiate_data_stream(
        &self,
        service: &LocalServiceConfig,
        protocol: &str,
    ) -> crate::Result<DataStream> {
        let compress = self
            .compression
            .get(&(service.name.clone(), protocol.to_string()))
            .copied()
            .unwrap_or(false);

        let raw: BoxedStream = match &self.transport {
            Transport::Libp2p { node, server } => {
                let protocol_id = if compress {
                    data_zstd_protocol()
                } else {
                    data_protocol()
                };
                let stream = node
                    .new_stream_with(
                        *server,
                        &protocol_id,
                        f2p_net::RelayPolicy::Direct,
                        CONTROL_TIMEOUT,
                    )
                    .await?;
                if let Some(info) = stream.conn_info().await?
                    && info.relayed
                {
                    return Err(Error::RelayOnly);
                }
                Box::new(stream.compat())
            }
            Transport::Direct { connection, .. } => {
                let kind = if compress {
                    STREAM_DATA_ZSTD
                } else {
                    STREAM_DATA
                };
                Box::new(
                    tokio::time::timeout(CONTROL_TIMEOUT, open_stream(connection, kind))
                        .await
                        .map_err(|_| Error::Timeout("direct data stream"))??,
                )
            }
        };

        let mut data = DataStream::with_compression(raw, compress, self.params);
        let service_name = sanitized(&service.name);
        let protocol_label = sanitized(protocol);
        data.set_compression_info(
            "client",
            &service_name,
            &f2p_net::short_peer_id(&self.server),
            &protocol_label,
        );
        let request = UnifiedMessage {
            r#type: MessageType::ServiceRequest as i32,
            ttl_ms: DEFAULT_TTL_MS,
            service_name: service.name.clone(),
            protocol: protocol.to_string(),
            service_password: service.password.as_str().to_owned(),
            ..UnifiedMessage::default()
        };
        tokio::time::timeout(CONTROL_TIMEOUT, async {
            write_message(&mut data, &request).await?;
            data.flush().await?;
            Ok::<(), Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("data stream service request"))??;
        let response = tokio::time::timeout(
            CONTROL_TIMEOUT,
            read_message_limited(&mut data, crate::data::DATA_MESSAGE_LIMIT),
        )
        .await
        .map_err(|_| Error::Timeout("service response"))??;
        if response.message_type() != Some(MessageType::ServiceResponse) {
            return Err(Error::Protocol(format!(
                "expected a service response, got {:?}",
                response.message_type()
            )));
        }
        if !response.success {
            return Err(Error::Service {
                code: response
                    .error_kind()
                    .unwrap_or(f2p_proto::ErrorCode::NoError),
                message: sanitized(&response.message),
            });
        }
        tracing::debug!(
            service = %service_name,
            protocol = %protocol_label,
            zstd = compress,
            mode = %self.transport_label(),
            "Proxying connection"
        );
        if protocol == "udp" {
            Ok(data.into_datagram())
        } else {
            Ok(data)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The monitor owns the control stream; cancelling it here lets the
        // heartbeat send CLIENT_SHUTDOWN instead of leaking the task.
        self.cancel.cancel();
    }
}

async fn stop_listeners(tasks: Vec<JoinHandle<()>>, cancel: &CancellationToken) {
    cancel.cancel();
    for mut task in tasks {
        // Listening tasks wake on the cancellation token and release their
        // sockets, including UDP sessions that hold a shared socket handle.
        if tokio::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

async fn abort_listeners(listeners: &mut Option<Vec<JoinHandle<()>>>, cancel: &CancellationToken) {
    if let Some(tasks) = listeners.take() {
        stop_listeners(tasks, cancel).await;
    }
}

fn is_safe_punch_target(ip: Ipv4Addr, allow_private: bool) -> bool {
    (allow_private && crate::server::is_private_or_cgnat(ip))
        || crate::server::is_global_unicast(ip)
}

fn spawn_tcp_listener(
    listener: TcpListener,
    service: LocalServiceConfig,
    current: CurrentSession,
    cancel: CancellationToken,
    limit: Arc<Semaphore>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cancel.cancelled() => return,
                accepted = listener.accept() => accepted,
            };
            let (connection, _) = match accepted {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(%error, "local TCP accept failed");
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = sleep(Duration::from_millis(100)) => {}
                    }
                    continue;
                }
            };
            // Acquire only for an actual connection: an idle listener must
            // not reserve one of the shared data-stream permits.
            let permit = tokio::select! {
                _ = cancel.cancelled() => return,
                permit = limit.clone().acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            let Some(session) = current.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                continue;
            };
            let service = service.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let session_cancel = session.cancel_token();
                match session.open_data_stream(&service, "tcp").await {
                    Ok(data) => {
                        tokio::select! {
                            _ = session_cancel.cancelled() => {}
                            result = copy_bidirectional_idle(connection, data, DATA_IDLE, TCP_BUFFER_SIZE) => {
                                if let Err(error) = result {
                                    tracing::debug!(%error, "forwarded connection ended");
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(
                            service = %service.name,
                            protocol = "tcp",
                            server = %f2p_net::short_peer_id(&session.server),
                            %error,
                            "Failed to create data stream to server"
                        );
                    }
                }
            });
        }
    })
}

fn protocol_open_error(protocol: &str, error: f2p_net::P2pError) -> Error {
    match error {
        f2p_net::P2pError::UnsupportedProtocols => Error::IncompatibleProtocol {
            protocol: protocol.to_string(),
        },
        error => Error::Host(error),
    }
}

async fn wait_for_direct(node: &f2p_net::Node, peer: f2p_net::PeerId, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if node.is_connected(peer).await.unwrap_or(false)
            && !node.is_relay_connection(peer).await.unwrap_or(true)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod listener_tests {
    use super::*;

    #[test]
    fn protocol_mismatch_reports_the_protocol_name() {
        let protocol = control_protocol();
        let error = protocol_open_error(&protocol, f2p_net::P2pError::UnsupportedProtocols);
        assert!(matches!(error, Error::IncompatibleProtocol { .. }));
        assert!(error.to_string().contains(protocol.as_str()));
    }

    #[tokio::test]
    async fn any_failed_listener_bind_is_fatal() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut services = vec![LocalServiceConfig {
            name: "busy".into(),
            local: occupied.local_addr().unwrap().to_string(),
            protocol: vec!["tcp".into()],
            enabled: true,
            ..Default::default()
        }];
        let current = CurrentSession::default();
        let cancel = CancellationToken::new();
        let limit = Arc::new(Semaphore::new(1));
        assert!(matches!(
            Client::start_listeners(&services, &current, &cancel, &limit).await,
            Err(Error::LocalListenerBind(_))
        ));
        services.push(LocalServiceConfig {
            name: "available".into(),
            local: "127.0.0.1:0".into(),
            protocol: vec!["udp".into()],
            enabled: true,
            ..Default::default()
        });
        assert!(matches!(
            Client::start_listeners(&services, &current, &cancel, &limit).await,
            Err(Error::LocalListenerBind(_))
        ));
        assert!(
            !cancel.is_cancelled(),
            "a failed listener startup must not cancel the client root token"
        );
        services.remove(0);
        let tasks = Client::start_listeners(&services, &current, &cancel, &limit)
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        tokio::task::yield_now().await;
        assert!(
            !tasks[0].is_finished(),
            "the listener should stay active until cancelled"
        );
        cancel.cancel();
        for task in tasks {
            task.await.unwrap();
        }
    }
}
