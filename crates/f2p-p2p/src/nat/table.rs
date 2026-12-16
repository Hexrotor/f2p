//! Port-mapping table and its maintenance loop.
//!
//! This type owns the mapping table and the device; the manager owns only the
//! listen-address sync.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};

use super::device::{Device, MappingError};

/// Mapping lifetime: one minute, renewed every third of it.
pub const MAPPING_DURATION: Duration = Duration::from_secs(60);
/// How long an external IP stays valid.
pub const CACHE_TIME: Duration = Duration::from_secs(15);
/// How often existing mappings are renewed.
pub const MAPPING_UPDATE: Duration = Duration::from_secs(20);
/// Consecutive connection-refused failures that trigger rediscovery.
pub const REDISCOVERY_THRESHOLD: u32 = 3;
/// Deadline for one discovery pass.
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// One `(protocol, port)` mapping key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Entry {
    pub protocol: String,
    pub port: u16,
}

struct State {
    /// A stored `0` means "the device refused this mapping" and
    /// `get_mapping` reports it as missing.
    mappings: HashMap<Entry, u16>,
    /// The last known external address.
    ext_addr: Option<IpAddr>,
    /// Set on close so new mappings are refused.
    closed: bool,
    /// Consecutive connection-refused failures.
    consecutive_failures: u32,
    /// Only one rediscovery at a time.
    rediscovering: bool,
    /// Guards this side's single-flight: `rediscovering` stays set for the
    /// whole discovery; this flag marks that the discovery is actually being
    /// driven here (there is no counterpart elsewhere because the background
    /// loop is the driver).
    rediscovery_running: bool,
    /// The current device; swapped during rediscovery.
    device: Arc<Device>,
}

/// The mapping table plus its maintenance loop.
pub struct Nat {
    state: Arc<Mutex<State>>,
    cancel: watch::Sender<bool>,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Injected discovery function, so rediscovery can find a replacement
    /// device after the router restarts.
    rediscover: Arc<dyn Fn() -> futures::future::BoxFuture<'static, Option<Device>> + Send + Sync>,
}

impl Nat {
    /// The device passed in has already been discovered and its external
    /// address read once; the background task is started here.
    pub fn discover(
        device: Device,
        rediscover: Arc<
            dyn Fn() -> futures::future::BoxFuture<'static, Option<Device>> + Send + Sync,
        >,
    ) -> Self {
        let ext_addr = device.external_address_cached();
        let state = Arc::new(Mutex::new(State {
            mappings: HashMap::new(),
            ext_addr,
            closed: false,
            consecutive_failures: 0,
            rediscovering: false,
            rediscovery_running: false,
            device: Arc::new(device),
        }));
        let (cancel, cancel_rx) = watch::channel(false);
        let handle = tokio::spawn(background(state.clone(), cancel_rx, rediscover.clone()));
        Self {
            state,
            cancel,
            handle: Mutex::new(Some(handle)),
            rediscover,
        }
    }

    /// Set `closed` under the mapping lock **before** cancelling, then wait
    /// for the background task, whose exit path deletes every mapping.
    ///
    /// Setting `closed` first is what makes a concurrent `add_mapping` fail
    /// with "closed" instead of inserting a mapping the exit path has already
    /// passed over.
    pub async fn close(&self) {
        {
            let mut s = self.state.lock().await;
            s.closed = true;
        }
        let _ = self.cancel.send(true);
        if let Some(h) = self.handle.lock().await.take() {
            let _ = h.await;
        }
    }

    /// Look up the external address for a mapped port.
    pub async fn get_mapping(&self, protocol: &str, port: u16) -> Option<SocketAddr> {
        let state = self.state.lock().await;
        let ext = state.ext_addr?;
        let ext_port = *state.mappings.get(&Entry {
            protocol: protocol.to_string(),
            port,
        })?;
        if ext_port == 0 {
            return None;
        }
        Some(SocketAddr::new(ext, ext_port))
    }

    /// The first mapping is established synchronously, before the call
    /// returns.
    pub async fn add_mapping(&self, protocol: &str, port: u16) -> Result<(), MappingError> {
        if protocol != "tcp" && protocol != "udp" {
            return Err(MappingError::Other(format!("invalid protocol: {protocol}")));
        }
        let mut state = self.state.lock().await;
        if state.closed {
            return Err(MappingError::Other("closed".into()));
        }
        let e = Entry {
            protocol: protocol.to_string(),
            port,
        };
        if state.mappings.contains_key(&e) {
            // Skip the work when the mapping already exists, which is what
            // keeps several transports on the same port from issuing
            // duplicate requests.
            return Ok(());
        }
        let ext_port = establish_mapping(&mut state, protocol, port).await;
        state.mappings.insert(e, ext_port);
        // The third consecutive `connection refused` trips the threshold and
        // sets `rediscovering`. Doing the rediscovery here — after the lock is
        // released — is the same moment without holding the state across a
        // 10 s discovery.
        drop(state);
        self.rediscover_if_due().await;
        Ok(())
    }

    /// Remove a mapping and delete it from the device.
    pub async fn remove_mapping(&self, protocol: &str, port: u16) -> Result<(), MappingError> {
        if protocol != "tcp" && protocol != "udp" {
            return Err(MappingError::Other(format!("invalid protocol: {protocol}")));
        }
        let mut state = self.state.lock().await;
        let e = Entry {
            protocol: protocol.to_string(),
            port,
        };
        if state.mappings.remove(&e).is_none() {
            return Err(MappingError::Other("unknown mapping".into()));
        }
        state.device.delete_port_mapping(protocol, port).await
    }
}

/// The result of one mapping attempt, before it is folded into the counters.
/// Splitting the device work out of [`State`] lets the renewal loop and
/// rediscovery re-establish mappings without holding the lock across a
/// network call, while still going through the same classification as a
/// first-time mapping.
enum Established {
    /// The device returned a non-zero external port.
    Mapped(u16),
    /// The device returned port 0 without an error.
    ZeroPort,
    /// The device refused the request.
    ConnectionRefused,
    /// Any other error, which is treated as transient.
    Transient,
}

impl Established {
    /// Fold the outcome into the failure counters and return the external
    /// port to store in the table.
    fn record(self, consecutive_failures: &mut u32, rediscovering: &mut bool) -> u16 {
        match self {
            Established::Mapped(port) => {
                *consecutive_failures = 0;
                port
            }
            Established::ZeroPort => 0,
            Established::ConnectionRefused => {
                *consecutive_failures += 1;
                if *consecutive_failures >= REDISCOVERY_THRESHOLD && !*rediscovering {
                    *rediscovering = true;
                    // The flag is what prevents concurrent attempts; the
                    // spawn itself happens in the background loop, which owns
                    // the ability to await discovery without blocking the
                    // caller.
                }
                0
            }
            Established::Transient => {
                // Non-connection errors are transient and reset the counter.
                *consecutive_failures = 0;
                0
            }
        }
    }
}

/// Timed mapping first, falling back to a permanent mapping for UPnP only,
/// then classify the result. Every caller — the synchronous `add_mapping`, the
/// 20 s renewal, and rediscovery — goes through this function, which is what
/// makes a renewal failure count toward the consecutive-failure counter like a
/// first-time mapping.
async fn establish_on(device: &Device, protocol: &str, internal_port: u16) -> Established {
    const COMMENT: &str = "libp2p";
    let mut result = device
        .add_port_mapping(protocol, internal_port, COMMENT, MAPPING_DURATION)
        .await;
    if result.is_err() && matches!(device, Device::Upnp(_)) {
        // Some UPnP hardware does not support mappings with a timeout, so
        // retry without one. NAT-PMP interprets lifetime 0 as delete, so it
        // must never take this fallback.
        result = device
            .add_port_mapping(protocol, internal_port, COMMENT, Duration::ZERO)
            .await;
    }
    match result {
        Ok(port) if port != 0 => Established::Mapped(port),
        Ok(_) => Established::ZeroPort,
        Err(err) if err.to_string().contains("connection refused") => {
            Established::ConnectionRefused
        }
        Err(_) => Established::Transient,
    }
}

/// Apply [`establish_on`] to the state's current device and fold the counters
/// back in. Used by the synchronous `add_mapping` path.
async fn establish_mapping(state: &mut State, protocol: &str, internal_port: u16) -> u16 {
    let device = state.device.clone();
    let established = establish_on(&device, protocol, internal_port).await;
    established.record(&mut state.consecutive_failures, &mut state.rediscovering)
}

/// The maintenance loop. One timer, re-armed to whichever update comes next;
/// a ticker is not used because establishing the mappings takes an unknown
/// amount of time.
///
/// `rediscover` is injected because the 20 s renewal goes through the same
/// establishment path and can therefore be the call that trips the
/// rediscovery threshold.
async fn background(
    state: Arc<Mutex<State>>,
    mut cancel: watch::Receiver<bool>,
    rediscover: Arc<dyn Fn() -> futures::future::BoxFuture<'static, Option<Device>> + Send + Sync>,
) {
    let mut next_mapping_update = tokio::time::Instant::now() + MAPPING_UPDATE;
    let mut next_addr_update = tokio::time::Instant::now() + CACHE_TIME;
    loop {
        let next = next_mapping_update.min(next_addr_update);
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {
                let now = tokio::time::Instant::now();
                if now >= next_mapping_update {
                    renew_mappings(&state).await;
                    run_rediscovery_if_due(&state, rediscover.as_ref()).await;
                    next_mapping_update = tokio::time::Instant::now() + MAPPING_UPDATE;
                }
                if now >= next_addr_update {
                    refresh_external_address(&state).await;
                    next_addr_update = tokio::time::Instant::now() + CACHE_TIME;
                }
            }
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    break;
                }
            }
        }
    }
    // The shutdown path: delete every mapping with a 10 s budget, then clear
    // the table.
    let mut state = state.lock().await;
    state.closed = true;
    let entries: Vec<Entry> = state.mappings.keys().cloned().collect();
    let device = state.device.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    for e in entries {
        let _ = tokio::time::timeout_at(deadline, device.delete_port_mapping(&e.protocol, e.port))
            .await;
    }
    state.mappings.clear();
}

/// The renewal half of the loop: snapshot the entries, re-establish each one,
/// and write back only those still present.
///
/// A renewal that starts failing updates the consecutive-failure counter and
/// can trip the rediscovery threshold. That matters in practice: a router
/// reboot leaves the device object alive but every request refused, and this
/// loop is the only thing that runs afterwards.
///
/// The device call and the counter update are serialised per entry: a
/// rediscovery that finishes mid-renewal replaces `state.device`, and the
/// outcome is only recorded if the device that answered is still current.
async fn renew_mappings(state: &Arc<Mutex<State>>) {
    let in_entries: Vec<Entry> = {
        let s = state.lock().await;
        if s.closed {
            return;
        }
        s.mappings.keys().cloned().collect()
    };
    for e in in_entries {
        let device = {
            let s = state.lock().await;
            if s.closed {
                return;
            }
            s.device.clone()
        };
        let established = establish_on(&device, &e.protocol, e.port).await;
        let mut guard = state.lock().await;
        let s = &mut *guard;
        if !s.mappings.contains_key(&e) {
            // The entry might have been deleted while the call was in flight.
            continue;
        }
        // The device may have been swapped while the call was in flight; the
        // outcome belongs to the device that answered, so only record it if
        // that is still the current one. The lock is per-entry here, so the
        // check stands in for holding it across the whole call.
        if !Arc::ptr_eq(&device, &s.device) {
            continue;
        }
        let port = established.record(&mut s.consecutive_failures, &mut s.rediscovering);
        s.mappings.insert(e, port);
    }
}

/// Refresh the cached external address.
async fn refresh_external_address(state: &Arc<Mutex<State>>) {
    let device = {
        let s = state.lock().await;
        if s.closed {
            return;
        }
        s.device.clone()
    };
    let addr = device.get_external_address().await;
    let mut s = state.lock().await;
    s.ext_addr = addr;
}

/// Rediscover the device, invoked by whoever sees `State.rediscovering` set.
async fn rediscover(
    state: &Arc<Mutex<State>>,
    discover: &(dyn Fn() -> futures::future::BoxFuture<'static, Option<Device>> + Send + Sync),
) {
    let Some(new_device) = discover().await else {
        let mut s = state.lock().await;
        s.rediscovering = false;
        return;
    };
    let ext_addr = new_device.get_external_address().await;
    {
        let mut s = state.lock().await;
        s.device = Arc::new(new_device);
        s.ext_addr = ext_addr;
        s.consecutive_failures = 0;
        s.rediscovering = false;
    }
    // Re-establish every existing mapping on the new device; those calls go
    // through the same classification, so a still-broken device keeps
    // counting failures.
    let entries: Vec<Entry> = {
        let s = state.lock().await;
        s.mappings.keys().cloned().collect()
    };
    let device = {
        let s = state.lock().await;
        s.device.clone()
    };
    for e in entries {
        let established = establish_on(&device, &e.protocol, e.port).await;
        let mut guard = state.lock().await;
        let s = &mut *guard;
        if s.mappings.contains_key(&e) {
            let port = established.record(&mut s.consecutive_failures, &mut s.rediscovering);
            s.mappings.insert(e, port);
        }
    }
}

/// Run rediscovery when `State.rediscovering` is set.
///
/// Two drivers can observe the flag (the 20 s loop and `add_mapping`), so a
/// separate `rediscovery_running` guard keeps exactly one discovery in
/// flight. `rediscovering` itself stays true for the whole run, so a renewal
/// that keeps failing during discovery cannot queue a second attempt.
async fn run_rediscovery_if_due(
    state: &Arc<Mutex<State>>,
    discover: &(dyn Fn() -> futures::future::BoxFuture<'static, Option<Device>> + Send + Sync),
) {
    let due = {
        let mut s = state.lock().await;
        if s.rediscovering && !s.rediscovery_running && !s.closed {
            s.rediscovery_running = true;
            true
        } else {
            false
        }
    };
    if !due {
        return;
    }
    rediscover(state, discover).await;
    state.lock().await.rediscovery_running = false;
}

impl Nat {
    /// Start rediscovery when the establishment path tripped the threshold.
    /// The caller drives it so the discovery future is not spawned from
    /// inside a lock-holding function.
    pub async fn rediscover_if_due(&self) {
        run_rediscovery_if_due(&self.state, self.rediscover.as_ref()).await;
    }
}

#[cfg(test)]
#[path = "table_tests.rs"]
mod tests;
