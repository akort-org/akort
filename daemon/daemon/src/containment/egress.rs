use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use bytes::Bytes;
#[cfg(unix)]
use http::header::{CONNECTION, HOST, HeaderName, HeaderValue};
#[cfg(unix)]
use http::{Method, Request, Response, StatusCode, Uri};
#[cfg(unix)]
use http_body_util::combinators::BoxBody;
#[cfg(unix)]
use http_body_util::{BodyExt, Empty, Full};
#[cfg(unix)]
use hyper::body::Incoming;
#[cfg(unix)]
use hyper::service::service_fn;
#[cfg(unix)]
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::containment::ContainmentError;

pub type ResolveFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, std::io::Error>> + Send + 'a>>;

pub trait DnsResolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> ResolveFuture<'a>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDnsResolver;

impl DnsResolver for SystemDnsResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> ResolveFuture<'a> {
        let host = host.to_owned();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            let mut ips = Vec::new();
            for addr in addrs {
                let ip = addr.ip().to_canonical();
                if !ips.contains(&ip) {
                    ips.push(ip);
                }
            }
            Ok(ips)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CidrRepr {
    V4 { network: Ipv4Addr, prefix_len: u8 },
    V6 { network: Ipv6Addr, prefix_len: u8 },
}

/// Constructors refuse any range overlapping loopback, native or IPv4-mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr(CidrRepr);

fn prefixes_overlap(a: u128, a_len: u8, b: u128, b_len: u8, bits: u8) -> bool {
    let common = a_len.min(b_len);
    common == 0 || (a >> (bits - common)) == (b >> (bits - common))
}

impl IpCidr {
    pub fn new_v4(network: Ipv4Addr, prefix_len: u8) -> Result<Self, String> {
        if prefix_len > 32 {
            return Err(format!("invalid IPv4 prefix length {prefix_len}"));
        }
        let loopback = u128::from(u32::from(Ipv4Addr::new(127, 0, 0, 0)));
        if prefixes_overlap(u128::from(u32::from(network)), prefix_len, loopback, 8, 32) {
            return Err(format!("CIDR {network}/{prefix_len} overlaps loopback"));
        }
        Ok(Self(CidrRepr::V4 {
            network,
            prefix_len,
        }))
    }

    pub fn new_v6(network: Ipv6Addr, prefix_len: u8) -> Result<Self, String> {
        if prefix_len > 128 {
            return Err(format!("invalid IPv6 prefix length {prefix_len}"));
        }
        let native = u128::from(Ipv6Addr::LOCALHOST);
        let mapped = u128::from(Ipv4Addr::new(127, 0, 0, 0).to_ipv6_mapped());
        let net = u128::from(network);
        if prefixes_overlap(net, prefix_len, native, 128, 128)
            || prefixes_overlap(net, prefix_len, mapped, 104, 128)
        {
            return Err(format!("CIDR {network}/{prefix_len} overlaps loopback"));
        }
        Ok(Self(CidrRepr::V6 {
            network,
            prefix_len,
        }))
    }

    pub fn parse(cidr: &str) -> Result<Self, String> {
        let (ip_str, len_str) = cidr
            .split_once('/')
            .ok_or_else(|| format!("invalid CIDR {cidr:?}: missing '/'"))?;
        let prefix_len: u8 = len_str
            .parse()
            .map_err(|_| format!("invalid CIDR prefix length in {cidr:?}"))?;
        let ip =
            IpAddr::from_str(ip_str).map_err(|_| format!("invalid IP address in CIDR {cidr:?}"))?;
        match ip {
            IpAddr::V4(v4) => Self::new_v4(v4, prefix_len),
            IpAddr::V6(v6) => Self::new_v6(v6, prefix_len),
        }
    }

    pub fn contains(self, ip: IpAddr) -> bool {
        match (self.0, ip.to_canonical()) {
            (
                CidrRepr::V4 {
                    network,
                    prefix_len,
                },
                IpAddr::V4(candidate),
            ) => {
                let mask = if prefix_len == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix_len)
                };
                (u32::from(network) & mask) == (u32::from(candidate) & mask)
            }
            (
                CidrRepr::V6 {
                    network,
                    prefix_len,
                },
                IpAddr::V6(candidate),
            ) => {
                let mask = if prefix_len == 0 {
                    0u128
                } else {
                    !0u128 << (128 - prefix_len)
                };
                (u128::from(network) & mask) == (u128::from(candidate) & mask)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressDenyReason {
    Loopback,
    LinkLocal,
    Unspecified,
    Multicast,
    HostInterface,
    PrivateOrReserved,
    InvalidTarget,
}

impl fmt::Display for EgressDenyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loopback => f.write_str("loopback"),
            Self::LinkLocal => f.write_str("link-local"),
            Self::Unspecified => f.write_str("unspecified"),
            Self::Multicast => f.write_str("multicast"),
            Self::HostInterface => f.write_str("host-interface"),
            Self::PrivateOrReserved => f.write_str("private-or-reserved"),
            Self::InvalidTarget => f.write_str("invalid-target"),
        }
    }
}

pub trait HostAddressProvider: Send + Sync + fmt::Debug {
    fn host_addresses(&self) -> std::io::Result<BTreeSet<IpAddr>>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHostAddresses;

impl HostAddressProvider for SystemHostAddresses {
    #[cfg(target_os = "linux")]
    fn host_addresses(&self) -> std::io::Result<BTreeSet<IpAddr>> {
        let mut ips =
            parse_proc_fib_trie_local_ips(&std::fs::read_to_string("/proc/net/fib_trie")?);
        match std::fs::read_to_string("/proc/net/if_inet6") {
            Ok(if_inet6) => ips.extend(parse_proc_if_inet6(&if_inet6)),
            // Absent only when the kernel has IPv6 disabled, so there are no v6 addresses to deny.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(ips)
    }

    #[cfg(not(target_os = "linux"))]
    fn host_addresses(&self) -> std::io::Result<BTreeSet<IpAddr>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "host interface discovery is only implemented on Linux",
        ))
    }
}

#[derive(Debug, Clone)]
pub struct EgressPolicy {
    pub extra_allowed_cidrs: Vec<IpCidr>,
    pub host_ips: BTreeSet<IpAddr>,
    pub host_addresses: Arc<dyn HostAddressProvider>,
    pub trusted_upstreams: BTreeSet<SocketAddr>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for EgressPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl EgressPolicy {
    pub fn new() -> Self {
        Self {
            extra_allowed_cidrs: Vec::new(),
            host_ips: BTreeSet::new(),
            host_addresses: Arc::new(SystemHostAddresses),
            trusted_upstreams: BTreeSet::new(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
        }
    }

    pub fn with_extra_allowed_cidr(mut self, cidr: IpCidr) -> Self {
        self.extra_allowed_cidrs.push(cidr);
        self
    }

    pub fn with_host_ip(mut self, ip: IpAddr) -> Self {
        self.host_ips.insert(ip.to_canonical());
        self
    }

    pub fn with_host_address_provider(mut self, provider: Arc<dyn HostAddressProvider>) -> Self {
        self.host_addresses = provider;
        self
    }

    /// Exact ip:port the proxy may dial even when the ip is loopback or private; neighbouring ports stay denied.
    pub fn with_trusted_upstream(mut self, addr: SocketAddr) -> Self {
        self.trusted_upstreams
            .insert(SocketAddr::new(addr.ip().to_canonical(), addr.port()));
        self
    }

    pub fn with_allowed_test_target(self, addr: SocketAddr) -> Self {
        self.with_trusted_upstream(addr)
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }
}

// Diagnostic listing only; enforcement goes through `HostAddressProvider` and fails closed.
pub fn enumerate_host_ips() -> BTreeSet<IpAddr> {
    SystemHostAddresses.host_addresses().unwrap_or_default()
}

/// [`enumerate_host_ips`] without masking failures, e.g. `Unsupported` off Linux.
pub fn try_enumerate_host_ips() -> std::io::Result<BTreeSet<IpAddr>> {
    SystemHostAddresses.host_addresses()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_fib_trie_local_ips(contents: &str) -> BTreeSet<IpAddr> {
    let mut ips = BTreeSet::new();
    let mut in_local = false;
    let mut current_ip: Option<Ipv4Addr> = None;
    for line in contents.lines() {
        if !line.starts_with(char::is_whitespace) && line.ends_with(':') {
            in_local = line == "Local:";
            current_ip = None;
            continue;
        }
        if !in_local {
            continue;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("|-- ") {
            current_ip = Ipv4Addr::from_str(rest.trim()).ok();
        } else if let Some(ip) = current_ip
            && trimmed.contains("host LOCAL")
        {
            ips.insert(IpAddr::V4(ip));
        }
    }
    ips
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_if_inet6(contents: &str) -> BTreeSet<IpAddr> {
    let mut ips = BTreeSet::new();
    for line in contents.lines() {
        let Some(hex_addr) = line.split_whitespace().next() else {
            continue;
        };
        if hex_addr.len() != 32 {
            continue;
        }
        let Ok(bytes) = hex::decode(hex_addr) else {
            continue;
        };
        if let Ok(octets) = <[u8; 16]>::try_from(bytes.as_slice()) {
            ips.insert(IpAddr::V6(Ipv6Addr::from(octets)).to_canonical());
        }
    }
    ips
}

fn is_ipv4_private_or_reserved(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    a == 10
        || (a == 100 && (64..=127).contains(&b))
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 240
}

fn is_ipv6_ula(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_public_global_unicast(v6: Ipv6Addr) -> bool {
    let segs = v6.segments();
    if (segs[0] & 0xe000) != 0x2000 {
        return false;
    }
    if segs[0] == 0x2002 {
        return false;
    }
    if segs[0] == 0x2001 {
        if segs[1] == 0x0db8 || segs[1] == 0x0000 || (segs[1] == 0x0002 && segs[2] == 0x0000) {
            return false;
        }
        if (segs[1] & 0xfff0) == 0x0010 || (segs[1] & 0xfff0) == 0x0020 {
            return false;
        }
    }
    true
}

pub fn validate_egress_ip(ip: IpAddr, policy: &EgressPolicy) -> Result<(), EgressDenyReason> {
    let canonical = ip.to_canonical();
    match canonical {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            if a == 127 {
                return Err(EgressDenyReason::Loopback);
            }
            if a == 0 {
                return Err(EgressDenyReason::Unspecified);
            }
            if a == 169 && b == 254 {
                return Err(EgressDenyReason::LinkLocal);
            }
            if v4.is_multicast() {
                return Err(EgressDenyReason::Multicast);
            }
            if policy.host_ips.contains(&IpAddr::V4(v4)) {
                return Err(EgressDenyReason::HostInterface);
            }
            if is_ipv4_private_or_reserved(v4) {
                if policy
                    .extra_allowed_cidrs
                    .iter()
                    .any(|cidr| cidr.contains(IpAddr::V4(v4)))
                {
                    return Ok(());
                }
                return Err(EgressDenyReason::PrivateOrReserved);
            }
            Ok(())
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            if v6.is_loopback() {
                return Err(EgressDenyReason::Loopback);
            }
            if v6.is_unspecified() {
                return Err(EgressDenyReason::Unspecified);
            }
            if (segs[0] & 0xffc0) == 0xfe80 {
                return Err(EgressDenyReason::LinkLocal);
            }
            if v6.is_multicast() {
                return Err(EgressDenyReason::Multicast);
            }
            // Reject deprecated IPv4-compatible ::/96 and NAT64 prefixes unconditionally.
            if segs[0..6] == [0; 6] {
                if (segs[6] >> 8) == 127 {
                    return Err(EgressDenyReason::Loopback);
                }
                return Err(EgressDenyReason::PrivateOrReserved);
            }
            if segs[0] == 0x0064 && segs[1] == 0xff9b {
                return Err(EgressDenyReason::PrivateOrReserved);
            }
            if segs[0..4] == [0, 0, 0, 0] && segs[4] == 0xffff && segs[5] == 0 {
                return Err(EgressDenyReason::PrivateOrReserved);
            }
            if policy.host_ips.contains(&IpAddr::V6(v6)) {
                return Err(EgressDenyReason::HostInterface);
            }
            if is_ipv6_ula(v6) {
                if policy
                    .extra_allowed_cidrs
                    .iter()
                    .any(|cidr| cidr.contains(IpAddr::V6(v6)))
                {
                    return Ok(());
                }
                return Err(EgressDenyReason::PrivateOrReserved);
            }
            if !is_ipv6_public_global_unicast(v6) {
                return Err(EgressDenyReason::PrivateOrReserved);
            }
            Ok(())
        }
    }
}

pub fn validate_egress_target(
    addr: SocketAddr,
    policy: &EgressPolicy,
) -> Result<(), EgressDenyReason> {
    if addr.port() == 0 {
        return Err(EgressDenyReason::InvalidTarget);
    }
    let canonical = SocketAddr::new(addr.ip().to_canonical(), addr.port());
    if policy.trusted_upstreams.contains(&canonical) {
        return Ok(());
    }
    validate_egress_ip(canonical.ip(), policy)
}

/// Dial-time gate: call immediately before dialing `addr`; reads the live host interface set.
pub fn validate_connect_target(
    addr: SocketAddr,
    policy: &EgressPolicy,
) -> Result<(), EgressResolveError> {
    let canonical = SocketAddr::new(addr.ip().to_canonical(), addr.port());
    validate_egress_target(canonical, policy)
        .map_err(|reason| EgressResolveError::Denied { addr, reason })?;
    if policy.trusted_upstreams.contains(&canonical) {
        return Ok(());
    }
    let live = policy
        .host_addresses
        .host_addresses()
        .map_err(|error| EgressResolveError::HostInterfacesUnavailable(error.to_string()))?;
    if live.contains(&canonical.ip()) {
        return Err(EgressResolveError::Denied {
            addr,
            reason: EgressDenyReason::HostInterface,
        });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum EgressResolveError {
    #[error("invalid egress target: {0}")]
    InvalidTarget(String),
    #[error("egress target {addr} denied ({reason})")]
    Denied {
        addr: SocketAddr,
        reason: EgressDenyReason,
    },
    #[error("DNS resolution failed for {host}: {error}")]
    DnsFailed { host: String, error: String },
    #[error("host interface discovery failed: {0}")]
    HostInterfacesUnavailable(String),
}

#[derive(Debug, thiserror::Error)]
#[cfg_attr(not(unix), allow(dead_code))]
enum ConnectError {
    #[error(transparent)]
    Rejected(#[from] EgressResolveError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

fn parse_inet_aton_part(part: &str) -> Option<u32> {
    if part.is_empty() {
        return None;
    }
    if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
        if hex.is_empty() {
            return None;
        }
        return u32::from_str_radix(hex, 16).ok();
    }
    if part.len() > 1 && part.starts_with('0') {
        return u32::from_str_radix(&part[1..], 8).ok();
    }
    part.parse::<u32>().ok()
}

fn parse_noncanonical_ipv4(host: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let nums: Vec<u32> = parts
        .iter()
        .map(|part| parse_inet_aton_part(part))
        .collect::<Option<Vec<_>>>()?;
    let value = match nums.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0x00ff_ffff => (*a << 24) | *b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (*a << 24) | (*b << 16) | *c,
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => {
            (*a << 24) | (*b << 16) | (*c << 8) | *d
        }
        _ => return None,
    };
    Some(Ipv4Addr::from(value))
}

pub async fn resolve_and_validate_pinned(
    host: &str,
    port: u16,
    policy: &EgressPolicy,
    resolver: &dyn DnsResolver,
) -> Result<Vec<SocketAddr>, EgressResolveError> {
    if port == 0 {
        return Err(EgressResolveError::InvalidTarget(
            "port must be non-zero".into(),
        ));
    }
    let raw = host.trim();
    if raw.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == b'%') {
        return Err(EgressResolveError::InvalidTarget(format!(
            "invalid host {host:?}"
        )));
    }
    let unbracketed = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    if unbracketed.is_empty() || unbracketed.contains(['[', ']']) {
        return Err(EgressResolveError::InvalidTarget(format!(
            "malformed bracketed host {host:?}"
        )));
    }
    if let Ok(ip) = IpAddr::from_str(unbracketed) {
        let addr = SocketAddr::new(ip.to_canonical(), port);
        validate_egress_target(addr, policy)
            .map_err(|reason| EgressResolveError::Denied { addr, reason })?;
        return Ok(vec![addr]);
    }
    if let Some(v4) = parse_noncanonical_ipv4(unbracketed) {
        let addr = SocketAddr::new(IpAddr::V4(v4), port);
        validate_egress_target(addr, policy)
            .map_err(|reason| EgressResolveError::Denied { addr, reason })?;
        return Ok(vec![addr]);
    }
    let lookup_host = unbracketed.trim_end_matches('.');
    if lookup_host.is_empty() {
        return Err(EgressResolveError::InvalidTarget("empty hostname".into()));
    }
    let resolved_ips = resolver.resolve(lookup_host, port).await.map_err(|error| {
        EgressResolveError::DnsFailed {
            host: lookup_host.to_owned(),
            error: error.to_string(),
        }
    })?;
    if resolved_ips.is_empty() {
        return Err(EgressResolveError::DnsFailed {
            host: lookup_host.to_owned(),
            error: "resolver returned no addresses".into(),
        });
    }
    let mut pinned = Vec::with_capacity(resolved_ips.len());
    for ip in resolved_ips {
        let addr = SocketAddr::new(ip.to_canonical(), port);
        validate_egress_target(addr, policy)
            .map_err(|reason| EgressResolveError::Denied { addr, reason })?;
        if !pinned.contains(&addr) {
            pinned.push(addr);
        }
    }
    Ok(pinned)
}

#[cfg_attr(not(unix), allow(dead_code))]
async fn connect_pinned(
    targets: &[SocketAddr],
    policy: &EgressPolicy,
) -> Result<TcpStream, ConnectError> {
    let mut last_error = None;
    for addr in targets {
        validate_connect_target(*addr, policy)?;
        match tokio::time::timeout(policy.connect_timeout, TcpStream::connect(*addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => {
                last_error = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("connect timeout dialing {addr}"),
                ));
            }
        }
    }
    Err(ConnectError::Io(last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no validated targets")
    })))
}

#[cfg(unix)]
fn connect_error_response(error: ConnectError) -> Response<BoxBody<Bytes, hyper::Error>> {
    match error {
        ConnectError::Rejected(error) => resolve_error_response(error),
        ConnectError::Io(error) => text_response(
            StatusCode::BAD_GATEWAY,
            format!("upstream connect failed: {error}"),
        ),
    }
}

#[cfg(unix)]
fn empty_body() -> BoxBody<Bytes, hyper::Error> {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

#[cfg(unix)]
fn text_response(
    status: StatusCode,
    body: impl Into<String>,
) -> Response<BoxBody<Bytes, hyper::Error>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(CONNECTION, "close")
        .body(
            Full::new(Bytes::from(body.into()))
                .map_err(|never| match never {})
                .boxed(),
        )
        .unwrap_or_else(|_| Response::new(empty_body()))
}

#[cfg(unix)]
fn resolve_error_response(error: EgressResolveError) -> Response<BoxBody<Bytes, hyper::Error>> {
    match error {
        EgressResolveError::Denied { addr, reason } => text_response(
            StatusCode::FORBIDDEN,
            format!("egress denied: {addr} ({reason})"),
        ),
        EgressResolveError::InvalidTarget(msg) => text_response(
            StatusCode::BAD_REQUEST,
            format!("invalid egress target: {msg}"),
        ),
        EgressResolveError::DnsFailed { host, error } => text_response(
            StatusCode::BAD_GATEWAY,
            format!("dns lookup failed for {host}: {error}"),
        ),
        EgressResolveError::HostInterfacesUnavailable(error) => text_response(
            StatusCode::FORBIDDEN,
            format!("egress denied: host interface discovery failed: {error}"),
        ),
    }
}

#[cfg(unix)]
fn strip_hop_by_hop_headers(headers: &mut http::HeaderMap) {
    let mut extra_to_remove: Vec<HeaderName> = Vec::new();
    for value in headers.get_all(CONNECTION) {
        if let Ok(text) = value.to_str() {
            for token in text.split(',') {
                if let Ok(name) = HeaderName::from_bytes(token.trim().as_bytes()) {
                    extra_to_remove.push(name);
                }
            }
        }
    }
    for name in [
        CONNECTION,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-authenticate"),
        HeaderName::from_static("proxy-authorization"),
        HeaderName::from_static("proxy-connection"),
        HeaderName::from_static("te"),
        HeaderName::from_static("trailer"),
        HeaderName::from_static("upgrade"),
    ] {
        headers.remove(name);
    }
    for name in extra_to_remove {
        headers.remove(name);
    }
}

#[derive(Debug, Default)]
struct TaskTracker {
    tasks: Mutex<Option<JoinSet<()>>>,
}

impl TaskTracker {
    #[cfg(unix)]
    fn new() -> Self {
        Self {
            tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    #[cfg(unix)]
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut guard = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(set) = guard.as_mut() {
            while set.try_join_next().is_some() {}
            set.spawn(task);
        }
    }

    fn close(&self) -> Option<JoinSet<()>> {
        self.tasks.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    async fn shutdown(&self) {
        if let Some(mut set) = self.close() {
            set.abort_all();
            while set.join_next().await.is_some() {}
        }
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
struct ProxyContext {
    policy: EgressPolicy,
    resolver: Arc<dyn DnsResolver>,
    tasks: TaskTracker,
}

#[cfg(unix)]
async fn handle_connect(
    req: Request<Incoming>,
    ctx: Arc<ProxyContext>,
) -> Response<BoxBody<Bytes, hyper::Error>> {
    if req.uri().path_and_query().is_some() {
        return text_response(
            StatusCode::BAD_REQUEST,
            "CONNECT URI must be authority-only",
        );
    }
    let Some(authority) = req.uri().authority() else {
        return text_response(StatusCode::BAD_REQUEST, "CONNECT requires host:port");
    };
    let Some(port) = authority.port_u16() else {
        return text_response(StatusCode::BAD_REQUEST, "CONNECT requires an explicit port");
    };
    let pinned = match resolve_and_validate_pinned(
        authority.host(),
        port,
        &ctx.policy,
        ctx.resolver.as_ref(),
    )
    .await
    {
        Ok(targets) => targets,
        Err(error) => return resolve_error_response(error),
    };
    let mut upstream = match connect_pinned(&pinned, &ctx.policy).await {
        Ok(stream) => stream,
        Err(error) => return connect_error_response(error),
    };
    ctx.tasks.spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            let mut client = TokioIo::new(upgraded);
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .body(empty_body())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

#[cfg(unix)]
async fn handle_http_forward(
    req: Request<Incoming>,
    ctx: Arc<ProxyContext>,
) -> Response<BoxBody<Bytes, hyper::Error>> {
    let uri = req.uri().clone();
    match uri.scheme_str() {
        Some("http") => {}
        Some(other) => {
            return text_response(
                StatusCode::FORBIDDEN,
                format!("unsupported egress scheme {other:?}; use http or CONNECT"),
            );
        }
        None => {
            return text_response(
                StatusCode::BAD_REQUEST,
                "forward proxy requests require an absolute http:// URI",
            );
        }
    }
    let Some(authority) = uri.authority() else {
        return text_response(StatusCode::BAD_REQUEST, "request URI missing host");
    };
    let port = authority.port_u16().unwrap_or(80);
    let host_header_str = if authority.port_u16().is_some() {
        format!("{}:{port}", authority.host())
    } else {
        authority.host().to_owned()
    };
    let pinned = match resolve_and_validate_pinned(
        authority.host(),
        port,
        &ctx.policy,
        ctx.resolver.as_ref(),
    )
    .await
    {
        Ok(targets) => targets,
        Err(error) => return resolve_error_response(error),
    };
    let upstream = match connect_pinned(&pinned, &ctx.policy).await {
        Ok(stream) => stream,
        Err(error) => return connect_error_response(error),
    };
    let origin_uri = match uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .parse::<Uri>()
    {
        Ok(parsed) => parsed,
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "invalid request path"),
    };
    let (mut parts, body) = req.into_parts();
    parts.uri = origin_uri;
    strip_hop_by_hop_headers(&mut parts.headers);
    if let Ok(host_val) = HeaderValue::from_str(&host_header_str) {
        parts.headers.insert(HOST, host_val);
    }
    parts
        .headers
        .insert(CONNECTION, HeaderValue::from_static("close"));
    let outbound_req = Request::from_parts(parts, body);

    let (mut sender, conn) =
        match hyper::client::conn::http1::handshake(TokioIo::new(upstream)).await {
            Ok(pair) => pair,
            Err(error) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    format!("upstream handshake failed: {error}"),
                );
            }
        };
    ctx.tasks.spawn(async move {
        let _ = conn.await;
    });

    let response = match tokio::time::timeout(
        ctx.policy.request_timeout,
        sender.send_request(outbound_req),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(error)) => {
            return text_response(
                StatusCode::BAD_GATEWAY,
                format!("upstream request failed: {error}"),
            );
        }
        Err(_) => {
            return text_response(StatusCode::GATEWAY_TIMEOUT, "upstream request timed out");
        }
    };
    let (mut resp_parts, resp_body) = response.into_parts();
    strip_hop_by_hop_headers(&mut resp_parts.headers);
    Response::from_parts(resp_parts, resp_body.boxed())
}

#[cfg(unix)]
async fn handle_proxy_request(
    req: Request<Incoming>,
    ctx: Arc<ProxyContext>,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, std::convert::Infallible> {
    let response = if req.method() == Method::CONNECT {
        handle_connect(req, ctx).await
    } else {
        handle_http_forward(req, ctx).await
    };
    Ok(response)
}

pub struct EgressProxyHandle {
    socket_path: PathBuf,
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
    connections: Arc<ProxyContext>,
}

impl EgressProxyHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.connections.tasks.shutdown().await;
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for EgressProxyHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        drop(self.connections.tasks.close());
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
pub async fn spawn_egress_proxy(
    socket_path: impl AsRef<Path>,
    policy: EgressPolicy,
    resolver: Arc<dyn DnsResolver>,
) -> Result<EgressProxyHandle, ContainmentError> {
    use std::os::unix::fs::PermissionsExt;
    let socket_path = socket_path.as_ref().to_path_buf();
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let listener = crate::server::bind_uds(&socket_path).await?;
    let ctx = Arc::new(ProxyContext {
        policy,
        resolver,
        tasks: TaskTracker::new(),
    });
    let connections = ctx.clone();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.wait_for(|v| *v) => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    let conn_ctx = ctx.clone();
                    ctx.tasks.spawn(async move {
                        let io = TokioIo::new(stream);
                        let service = service_fn(move |req| {
                            handle_proxy_request(req, conn_ctx.clone())
                        });
                        let conn = hyper::server::conn::http1::Builder::new()
                            .preserve_header_case(true)
                            .title_case_headers(true)
                            .serve_connection(io, service)
                            .with_upgrades();
                        let _ = conn.await;
                    });
                }
            }
        }
    });
    Ok(EgressProxyHandle {
        socket_path,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
        connections,
    })
}

#[cfg(not(unix))]
pub async fn spawn_egress_proxy(
    _socket_path: impl AsRef<Path>,
    _policy: EgressPolicy,
    _resolver: Arc<dyn DnsResolver>,
) -> Result<EgressProxyHandle, ContainmentError> {
    Err(ContainmentError::ContainmentUnavailable {
        reason: "Unix-socket egress proxy requires Unix".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_public_and_blocks_all_non_public_and_mapped_ips() {
        let mut policy = EgressPolicy::new();
        let synthetic_host_ip: IpAddr = "93.184.216.34".parse().expect("ip");
        policy = policy.with_host_ip(synthetic_host_ip);

        assert_eq!(
            validate_egress_ip("1.1.1.1".parse().expect("ip"), &policy),
            Ok(())
        );
        assert_eq!(
            validate_egress_ip("2606:4700:4700::1111".parse().expect("ip"), &policy),
            Ok(())
        );

        let blocked = [
            ("127.0.0.1", EgressDenyReason::Loopback),
            ("127.0.0.53", EgressDenyReason::Loopback),
            ("::1", EgressDenyReason::Loopback),
            ("::ffff:127.0.0.1", EgressDenyReason::Loopback),
            ("::ffff:127.0.0.53", EgressDenyReason::Loopback),
            ("169.254.169.254", EgressDenyReason::LinkLocal),
            ("::ffff:169.254.169.254", EgressDenyReason::LinkLocal),
            ("fe80::1", EgressDenyReason::LinkLocal),
            ("0.0.0.0", EgressDenyReason::Unspecified),
            ("0.1.2.3", EgressDenyReason::Unspecified),
            ("::", EgressDenyReason::Unspecified),
            ("::ffff:0.0.0.0", EgressDenyReason::Unspecified),
            ("224.0.0.1", EgressDenyReason::Multicast),
            ("ff02::1", EgressDenyReason::Multicast),
            ("93.184.216.34", EgressDenyReason::HostInterface),
            ("::ffff:93.184.216.34", EgressDenyReason::HostInterface),
            ("10.0.0.1", EgressDenyReason::PrivateOrReserved),
            ("172.16.0.1", EgressDenyReason::PrivateOrReserved),
            ("192.168.1.1", EgressDenyReason::PrivateOrReserved),
            ("100.64.0.1", EgressDenyReason::PrivateOrReserved),
            ("fc00::1", EgressDenyReason::PrivateOrReserved),
            ("fd12:3456::1", EgressDenyReason::PrivateOrReserved),
            ("255.255.255.255", EgressDenyReason::PrivateOrReserved),
            ("64:ff9b::127.0.0.1", EgressDenyReason::PrivateOrReserved),
        ];
        for (raw, expected) in blocked {
            let ip: IpAddr = raw.parse().expect("parse ip");
            assert_eq!(validate_egress_ip(ip, &policy), Err(expected), "ip={raw}");
        }

        let policy_with_cidr =
            policy.with_extra_allowed_cidr(IpCidr::parse("10.20.0.0/16").expect("cidr"));
        assert_eq!(
            validate_egress_ip("10.20.1.5".parse().expect("ip"), &policy_with_cidr),
            Ok(())
        );
        assert_eq!(
            validate_egress_ip("10.21.1.5".parse().expect("ip"), &policy_with_cidr),
            Err(EgressDenyReason::PrivateOrReserved)
        );
        assert_eq!(
            validate_egress_ip("127.0.0.1".parse().expect("ip"), &policy_with_cidr),
            Err(EgressDenyReason::Loopback)
        );
    }

    #[test]
    fn refuses_cidrs_overlapping_loopback() {
        for raw in [
            "127.0.0.0/8",
            "127.0.0.1/32",
            "127.5.0.0/16",
            "0.0.0.0/0",
            "126.0.0.0/7",
            "::1/128",
            "::/0",
            "::ffff:127.0.0.1/128",
            "::ffff:0.0.0.0/96",
            "::ffff:7f00:0/104",
            "::ffff:0:0/80",
            "::/1",
            "::/79",
        ] {
            assert!(IpCidr::parse(raw).is_err(), "cidr={raw}");
        }
        for raw in [
            "10.0.0.0/8",
            "128.0.0.0/1",
            "fd00::/8",
            "::ffff:a00:0/104",
            "::ffff:8000:0/105",
        ] {
            assert!(IpCidr::parse(raw).is_ok(), "cidr={raw}");
        }
    }

    #[test]
    fn trusted_upstream_requires_exact_ip_and_port() {
        let trusted: SocketAddr = "127.0.0.1:11434".parse().expect("addr");
        let private: SocketAddr = "10.1.2.3:8080".parse().expect("addr");
        let mapped: SocketAddr = "[::ffff:10.1.2.3]:8080".parse().expect("addr");
        let policy = EgressPolicy::new()
            .with_host_address_provider(Arc::new(MutableHostAddresses(Mutex::new(BTreeSet::new()))))
            .with_trusted_upstream(trusted)
            .with_trusted_upstream(private);
        for ok in [trusted, private, mapped] {
            assert_eq!(validate_egress_target(ok, &policy), Ok(()), "{ok}");
            assert!(validate_connect_target(ok, &policy).is_ok(), "{ok}");
        }
        for neighbor in [
            "127.0.0.1:11435",
            "127.0.0.2:11434",
            "10.1.2.3:8081",
            "10.1.2.4:8080",
        ] {
            let addr: SocketAddr = neighbor.parse().expect("addr");
            assert!(validate_egress_target(addr, &policy).is_err(), "{neighbor}");
            assert!(
                validate_connect_target(addr, &policy).is_err(),
                "{neighbor}"
            );
        }
        let zero: SocketAddr = "10.1.2.3:0".parse().expect("addr");
        let zero_policy = policy.with_trusted_upstream(zero);
        assert_eq!(
            validate_egress_target(zero, &zero_policy),
            Err(EgressDenyReason::InvalidTarget)
        );
    }

    #[test]
    fn parses_proc_net_host_ips() {
        let sample_fib = "\
Main:\n\
  +-- 0.0.0.0/0 3 0 5\n\
     |-- 10.0.0.1\n\
        /32 universe UNICAST\n\
Local:\n\
  +-- 0.0.0.0/0 3 1 6\n\
     |-- 192.168.0.2\n\
        /32 host LOCAL\n\
     |-- 100.108.69.38\n\
        /32 host LOCAL\n\
     |-- 192.168.0.255\n\
        /32 link BROADCAST\n";
        let v4s = parse_proc_fib_trie_local_ips(sample_fib);
        assert!(v4s.contains(&"192.168.0.2".parse().expect("ip")));
        assert!(v4s.contains(&"100.108.69.38".parse().expect("ip")));
        assert!(!v4s.contains(&"10.0.0.1".parse().expect("ip")));
        assert!(!v4s.contains(&"192.168.0.255".parse().expect("ip")));

        let sample_v6 = "\
00000000000000000000000000000001 01 80 10 80 lo\n\
fd7a115ca1e0000000000000ec3b4527 03 80 00 80 tailscale0\n";
        let v6s = parse_proc_if_inet6(sample_v6);
        assert!(v6s.contains(&"::1".parse().expect("ip")));
        assert!(v6s.contains(&"fd7a:115c:a1e0::ec3b:4527".parse().expect("ip")));
    }

    #[derive(Debug, Default)]
    struct MutableHostAddresses(Mutex<BTreeSet<IpAddr>>);

    impl HostAddressProvider for MutableHostAddresses {
        fn host_addresses(&self) -> std::io::Result<BTreeSet<IpAddr>> {
            Ok(self.0.lock().expect("lock").clone())
        }
    }

    #[derive(Debug)]
    struct FailingHostAddresses;

    impl HostAddressProvider for FailingHostAddresses {
        fn host_addresses(&self) -> std::io::Result<BTreeSet<IpAddr>> {
            Err(std::io::Error::other("netlink unavailable"))
        }
    }

    #[cfg(unix)]
    struct TestDir(PathBuf);

    #[cfg(unix)]
    impl TestDir {
        fn new() -> Self {
            // Unix socket paths must stay under SUN_LEN, so avoid a long $TMPDIR.
            let id = uuid::Uuid::now_v7().simple().to_string();
            Self(PathBuf::from("/tmp").join(format!("akeg-{}", &id[id.len() - 12..])))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct NoDns;

    #[cfg(unix)]
    impl DnsResolver for NoDns {
        fn resolve<'a>(&'a self, _host: &'a str, _port: u16) -> ResolveFuture<'a> {
            Box::pin(async { Err(std::io::Error::other("dns disabled in test")) })
        }
    }

    #[test]
    fn connect_denies_address_assigned_after_proxy_startup() {
        let live = Arc::new(MutableHostAddresses::default());
        let policy = EgressPolicy::new().with_host_address_provider(live.clone());
        let target: SocketAddr = "93.184.216.34:443".parse().expect("addr");
        assert!(validate_connect_target(target, &policy).is_ok());

        live.0.lock().expect("lock").insert(target.ip());
        assert!(matches!(
            validate_connect_target(target, &policy),
            Err(EgressResolveError::Denied {
                reason: EgressDenyReason::HostInterface,
                ..
            })
        ));
        let mapped: SocketAddr = "[::ffff:93.184.216.34]:443".parse().expect("addr");
        assert!(matches!(
            validate_connect_target(mapped, &policy),
            Err(EgressResolveError::Denied {
                reason: EgressDenyReason::HostInterface,
                ..
            })
        ));
    }

    #[test]
    fn connect_fails_closed_when_host_interface_discovery_fails() {
        let policy = EgressPolicy::new().with_host_address_provider(Arc::new(FailingHostAddresses));
        let target: SocketAddr = "1.1.1.1:443".parse().expect("addr");
        assert!(matches!(
            validate_connect_target(target, &policy),
            Err(EgressResolveError::HostInterfacesUnavailable(_))
        ));
    }

    #[derive(Debug)]
    struct SequencedHostAddresses {
        calls: std::sync::atomic::AtomicUsize,
        per_call: Vec<BTreeSet<IpAddr>>,
    }

    impl HostAddressProvider for SequencedHostAddresses {
        fn host_addresses(&self) -> std::io::Result<BTreeSet<IpAddr>> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.per_call[call.min(self.per_call.len() - 1)].clone())
        }
    }

    #[tokio::test]
    async fn fallback_dial_revalidates_live_interfaces_before_each_attempt() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let refused_addr = closed.local_addr().expect("addr");
        drop(closed);
        let fallback: SocketAddr = "93.184.216.34:443".parse().expect("addr");
        let provider = Arc::new(SequencedHostAddresses {
            calls: Default::default(),
            per_call: vec![BTreeSet::new(), BTreeSet::from([fallback.ip()])],
        });
        let policy = EgressPolicy::new()
            .with_host_address_provider(provider.clone())
            .with_allowed_test_target(refused_addr);
        assert!(validate_connect_target(fallback, &policy).is_ok());

        let result = connect_pinned(&[refused_addr, fallback], &policy).await;
        assert!(matches!(
            result,
            Err(ConnectError::Rejected(EgressResolveError::Denied {
                addr,
                reason: EgressDenyReason::HostInterface,
            })) if addr == fallback
        ));
    }

    #[cfg(unix)]
    async fn send_connect(sock: &Path, authority: &str) -> (tokio::net::UnixStream, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut client = tokio::net::UnixStream::connect(sock)
            .await
            .expect("dial proxy");
        client
            .write_all(
                format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes(),
            )
            .await
            .expect("write CONNECT");
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = client.read(&mut byte).await.expect("read response");
            if n == 0 {
                break;
            }
            head.push(byte[0]);
        }
        (client, String::from_utf8_lossy(&head).into_owned())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn proxy_denies_live_host_interface_and_discovery_failure_without_dialing() {
        let dir = TestDir::new();
        let live = Arc::new(MutableHostAddresses::default());
        live.0
            .lock()
            .expect("lock")
            .insert("93.184.216.34".parse().expect("ip"));
        let sock = dir.path().join("live/egress.sock");
        let proxy = spawn_egress_proxy(
            &sock,
            EgressPolicy::new().with_host_address_provider(live),
            Arc::new(NoDns),
        )
        .await
        .expect("spawn proxy");
        let (_client, head) = send_connect(&sock, "93.184.216.34:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        proxy.shutdown().await;

        let sock = dir.path().join("failing/egress.sock");
        let proxy = spawn_egress_proxy(
            &sock,
            EgressPolicy::new().with_host_address_provider(Arc::new(FailingHostAddresses)),
            Arc::new(NoDns),
        )
        .await
        .expect("spawn proxy");
        let (_client, head) = send_connect(&sock, "1.1.1.1:443").await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        proxy.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_closes_open_tunnel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let upstream_addr = upstream.local_addr().expect("upstream addr");
        let dir = TestDir::new();
        let sock = dir.path().join("tunnel/egress.sock");
        let proxy = spawn_egress_proxy(
            &sock,
            EgressPolicy::new()
                .with_host_address_provider(Arc::new(MutableHostAddresses::default()))
                .with_allowed_test_target(upstream_addr),
            Arc::new(NoDns),
        )
        .await
        .expect("spawn proxy");

        let (mut client, head) = send_connect(&sock, &upstream_addr.to_string()).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let (mut server_side, _) = upstream.accept().await.expect("accept tunnel");
        client
            .write_all(b"ping")
            .await
            .expect("write through tunnel");
        let mut buf = [0u8; 4];
        server_side
            .read_exact(&mut buf)
            .await
            .expect("read through tunnel");
        assert_eq!(&buf, b"ping");

        tokio::time::timeout(Duration::from_secs(5), proxy.shutdown())
            .await
            .expect("shutdown joins tunnels");

        let mut rest = Vec::new();
        let upstream_read =
            tokio::time::timeout(Duration::from_secs(5), server_side.read_to_end(&mut rest))
                .await
                .expect("upstream side closed by shutdown");
        assert!(upstream_read.is_ok_and(|n| n == 0));
        let client_read =
            tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest))
                .await
                .expect("client side closed by shutdown");
        assert!(client_read.is_ok_and(|n| n == 0));
    }
}
