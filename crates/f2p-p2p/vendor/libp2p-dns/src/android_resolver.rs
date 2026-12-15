//! DNS resolver backed by Android's system resolver APIs.
//!
//! hickory-resolver reads Android's DNS servers through ndk-context/JNI, which
//! only works inside an Android application process whose JNI glue initialized
//! that context. A native executable run from a shell (adb, Termux, ...) has no
//! such context. A/AAAA lookups use bionic `getaddrinfo`; TXT lookups use the
//! netd resolver API on Android 10+, and hickory with the `net.dns*` system
//! properties on older releases.

use std::{
    ffi::{CStr, CString},
    net::{IpAddr, ToSocketAddrs},
    os::raw::{c_char, c_int, c_void},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use hickory_resolver::{
    TokioResolver,
    config::{NameServerConfig, ResolverConfig, ResolverOpts},
    lookup::Lookup,
    lookup_ip::LookupIp,
    net::{NetError as ResolveError, runtime::TokioRuntimeProvider},
    proto::{
        op::{Message, Query},
        rr::{
            DNSClass, Name, RData, Record, RecordType,
            rdata::{A, AAAA},
        },
    },
};

const NS_C_IN: c_int = 1;
const NS_T_TXT: c_int = 16;
const MAX_RESPONSE: usize = 65535;
const TTL_SECONDS: u32 = 60;
const RESOLVER_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_SLICE: Duration = Duration::from_millis(100);
const PROPERTY_VALUES: [&CStr; 4] = [c"net.dns1", c"net.dns2", c"net.dns3", c"net.dns4"];

unsafe extern "C" {
    fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
}

type NQueryFn = unsafe extern "C" fn(u64, *const c_char, c_int, c_int, u32) -> c_int;
type NResultFn = unsafe extern "C" fn(c_int, *mut c_int, *mut u8, usize) -> c_int;
type NCancelFn = unsafe extern "C" fn(c_int);

struct ResolverApi {
    nquery: NQueryFn,
    nresult: NResultFn,
    cancel: Option<NCancelFn>,
}

fn resolver_api() -> Option<&'static ResolverApi> {
    static API: OnceLock<Option<ResolverApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        // libandroid.so is the public NDK library; libandroid_net.so is a
        // fallback for builds where the symbols live there instead.
        for handle in [
            libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW),
            libc::dlopen(c"libandroid_net.so".as_ptr(), libc::RTLD_NOW),
        ] {
            if !handle.is_null()
                && let Some(api) = load_api(handle)
            {
                return Some(api);
            }
        }
        None
    })
    .as_ref()
}

fn load_api(handle: *mut c_void) -> Option<ResolverApi> {
    unsafe {
        let query_symbol = libc::dlsym(handle, c"android_res_nquery".as_ptr());
        let result_symbol = libc::dlsym(handle, c"android_res_nresult".as_ptr());
        if query_symbol.is_null() || result_symbol.is_null() {
            return None;
        }
        let cancel_symbol = libc::dlsym(handle, c"android_res_cancel".as_ptr());
        let cancel = if cancel_symbol.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, NCancelFn>(cancel_symbol))
        };
        Some(ResolverApi {
            nquery: std::mem::transmute::<*mut c_void, NQueryFn>(query_symbol),
            nresult: std::mem::transmute::<*mut c_void, NResultFn>(result_symbol),
            cancel,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AndroidResolver;

#[derive(Clone, Copy)]
enum Family {
    Any,
    V4,
    V6,
}

impl Family {
    fn accepts(self, ip: IpAddr) -> bool {
        match self {
            Self::Any => true,
            Self::V4 => ip.is_ipv4(),
            Self::V6 => ip.is_ipv6(),
        }
    }

    fn record_type(self) -> RecordType {
        match self {
            Self::Any | Self::V4 => RecordType::A,
            Self::V6 => RecordType::AAAA,
        }
    }
}

impl crate::Resolver for AndroidResolver {
    async fn lookup_ip(&self, name: String) -> Result<LookupIp, ResolveError> {
        let lookup = lookup_ips(name, Family::Any).await?;
        Ok(lookup.into())
    }

    async fn ipv4_lookup(&self, name: String) -> Result<Lookup, ResolveError> {
        lookup_ips(name, Family::V4).await
    }

    async fn ipv6_lookup(&self, name: String) -> Result<Lookup, ResolveError> {
        lookup_ips(name, Family::V6).await
    }

    async fn txt_lookup(&self, name: String) -> Result<Lookup, ResolveError> {
        if resolver_api().is_some() {
            let cancel = Arc::new(AtomicBool::new(false));
            let _guard = CancelFlag(cancel.clone());
            let query_name = name.clone();
            tokio::task::spawn_blocking(move || blocking_txt_lookup(&query_name, &cancel))
                .await
                .map_err(|error| ResolveError::from(error.to_string()))?
        } else {
            txt_lookup_via_properties(name).await
        }
    }
}

struct CancelFlag(Arc<AtomicBool>);

impl Drop for CancelFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

async fn lookup_ips(name: String, family: Family) -> Result<Lookup, ResolveError> {
    let query_name = name.clone();
    let ips = tokio::task::spawn_blocking(move || blocking_lookup_ips(&name, family))
        .await
        .map_err(|error| ResolveError::from(error.to_string()))??;
    let name = Name::from_str_relaxed(&query_name)
        .map_err(|error| ResolveError::from(error.to_string()))?;
    let query = Query::query(name.clone(), family.record_type());
    let records = ips.into_iter().map(|ip| {
        let rdata = match ip {
            IpAddr::V4(v4) => RData::A(A(v4)),
            IpAddr::V6(v6) => RData::AAAA(AAAA(v6)),
        };
        Record::from_rdata(name.clone(), TTL_SECONDS, rdata)
    });
    Ok(Lookup::new_with_deadline(
        query,
        records,
        Instant::now() + Duration::from_secs(TTL_SECONDS as u64),
    ))
}

fn blocking_lookup_ips(name: &str, family: Family) -> Result<Vec<IpAddr>, ResolveError> {
    let mut ips = Vec::new();
    for addr in (name, 0u16).to_socket_addrs()? {
        let ip = addr.ip();
        if family.accepts(ip) && !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    if ips.is_empty() {
        return Err(ResolveError::from(format!(
            "no matching address records for {name}"
        )));
    }
    Ok(ips)
}

fn blocking_txt_lookup(name: &str, cancel: &AtomicBool) -> Result<Lookup, ResolveError> {
    let Some(api) = resolver_api() else {
        return Err(ResolveError::from(
            "Android system resolver API unavailable",
        ));
    };
    let response = query_with_resolver_api(api, name, cancel)?;
    parse_txt_response(name, &response)
}

fn query_with_resolver_api(
    api: &ResolverApi,
    name: &str,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, ResolveError> {
    let c_name = CString::new(name).map_err(|error| ResolveError::from(error.to_string()))?;
    let fd = unsafe { (api.nquery)(0, c_name.as_ptr(), NS_C_IN, NS_T_TXT, 0) };
    if fd < 0 {
        return Err(ResolveError::from(format!(
            "android_res_nquery failed: {}",
            std::io::Error::from_raw_os_error(-fd)
        )));
    }
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let deadline = Instant::now() + RESOLVER_TIMEOUT;
    loop {
        if cancel.load(Ordering::Acquire) {
            cancel_or_close(api, fd);
            return Err(ResolveError::from("TXT lookup cancelled"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            cancel_or_close(api, fd);
            return Err(ResolveError::from("android_res_nquery timed out"));
        }
        let wait = remaining.min(POLL_SLICE);
        let timeout_ms = wait.as_millis().clamp(1, c_int::MAX as u128) as c_int;
        let ready = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if ready > 0 {
            break;
        }
        if ready == 0 {
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        cancel_or_close(api, fd);
        return Err(ResolveError::from(format!(
            "android_res_nquery poll failed: {error}"
        )));
    }
    let mut buffer = vec![0u8; MAX_RESPONSE];
    let mut rcode = 0;
    let result = unsafe { (api.nresult)(fd, &mut rcode, buffer.as_mut_ptr(), buffer.len()) };
    if result < 0 {
        return Err(ResolveError::from(format!(
            "android_res_nresult failed: {}",
            std::io::Error::from_raw_os_error(-result)
        )));
    }
    let length = result as usize;
    if length > buffer.len() {
        return Err(ResolveError::from("oversized DNS response"));
    }
    if rcode != 0 {
        return Err(ResolveError::from(format!(
            "DNS query returned rcode {rcode}"
        )));
    }
    buffer.truncate(length);
    Ok(buffer)
}

/// Abandon a pending resolver query. `android_res_cancel` closes the descriptor
/// itself, so only close it directly when cancellation is unavailable.
fn cancel_or_close(api: &ResolverApi, fd: c_int) {
    if let Some(cancel) = api.cancel {
        unsafe { cancel(fd) };
    } else {
        unsafe { libc::close(fd) };
    }
}

async fn txt_lookup_via_properties(name: String) -> Result<Lookup, ResolveError> {
    let servers: Vec<NameServerConfig> = system_dns_servers()
        .into_iter()
        .map(NameServerConfig::udp_and_tcp)
        .collect();
    if servers.is_empty() {
        return Err(ResolveError::from(
            "Android system DNS server properties are unavailable",
        ));
    }
    let resolver = TokioResolver::builder_with_config(
        ResolverConfig::from_parts(None, Vec::new(), servers),
        TokioRuntimeProvider::default(),
    )
    .with_options(ResolverOpts::default())
    .build()
    .map_err(|error| ResolveError::from(error.to_string()))?;
    resolver.txt_lookup(name).await
}

fn system_dns_servers() -> Vec<IpAddr> {
    let mut servers = Vec::new();
    let mut buffer = [0 as c_char; 256];
    for property in PROPERTY_VALUES {
        let length = unsafe { __system_property_get(property.as_ptr(), buffer.as_mut_ptr()) };
        if length <= 0 {
            continue;
        }
        let value = unsafe { CStr::from_ptr(buffer.as_ptr()) };
        let Ok(text) = value.to_str() else {
            continue;
        };
        let Ok(ip) = text.trim().parse::<IpAddr>() else {
            continue;
        };
        if !ip.is_unspecified() && !servers.contains(&ip) {
            servers.push(ip);
        }
    }
    servers
}

fn parse_txt_response(name: &str, response: &[u8]) -> Result<Lookup, ResolveError> {
    let message =
        Message::from_vec(response).map_err(|error| ResolveError::from(error.to_string()))?;
    if message.queries.len() != 1 {
        return Err(ResolveError::from(
            "DNS response must contain exactly one question",
        ));
    }
    let question = &message.queries[0];
    if question.query_type() != RecordType::TXT || question.query_class() != DNSClass::IN {
        return Err(ResolveError::from(
            "DNS response question type or class does not match the request",
        ));
    }
    let query_name =
        Name::from_str_relaxed(name).map_err(|error| ResolveError::from(error.to_string()))?;
    let expected = query_name
        .to_ascii()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let actual = question
        .name()
        .to_ascii()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if actual != expected {
        return Err(ResolveError::from(
            "DNS response question does not match the request",
        ));
    }
    let query = Query::query(query_name, RecordType::TXT);
    let answers: Vec<Record> = message
        .answers
        .into_iter()
        .filter(|record| matches!(record.data, RData::TXT(_)))
        .collect();
    if answers.is_empty() {
        return Err(ResolveError::from(format!(
            "no TXT records found for {name}"
        )));
    }
    Ok(Lookup::new_with_deadline(
        query,
        answers,
        Instant::now() + Duration::from_secs(TTL_SECONDS as u64),
    ))
}
