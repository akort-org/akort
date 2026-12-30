// SPDX-License-Identifier: AGPL-3.0-only
//! Passive-only CLIProxy client: `GET /v0/management/auth-files` reads, never `api-call` probes.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, HeaderValue, USER_AGENT};
use http::{Method, Request, Uri};
use http_body_util::{BodyExt, Empty};
use hyper::body::Body;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer};
use zeroize::Zeroizing;

use super::accounts::secret_key;
use crate::Io;
use akort_accounts::endpoint_uri::route_uri;
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::net::tls_client_config;
use akort_daemon_kernel::session::QuotaWindowSample;

/// The only path this client ever requests.
pub const MANAGEMENT_AUTH_FILES_PATH: &str = "/v0/management/auth-files";
/// Largest response body accepted, enforced while streaming.
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_BASE_URL_BYTES: usize = 2048;
const CLIENT_USER_AGENT: &str = concat!("akort/", env!("CARGO_PKG_VERSION"));

/// Bounds on one management read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CliProxyLimits {
    pub connect_timeout: Duration,
    pub total_timeout: Duration,
    pub max_body_bytes: usize,
}

impl Default for CliProxyLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(15),
            max_body_bytes: MAX_BODY_BYTES,
        }
    }
}

impl CliProxyLimits {
    /// Limits may only be tightened below the defaults.
    fn clamped(self) -> Self {
        let max = Self::default();
        Self {
            connect_timeout: self.connect_timeout.min(max.connect_timeout),
            total_timeout: self.total_timeout.min(max.total_timeout),
            max_body_bytes: self.max_body_bytes.min(max.max_body_bytes),
        }
    }
}

/// A failed read; no variant carries the URL, the key or any response text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliProxyError {
    #[error("cliproxy base url rejected")]
    InvalidBaseUrl,
    #[error("cliproxy management key is not a valid header value")]
    InvalidManagementKey,
    #[error("cliproxy management key is not in the secret store")]
    ManagementKeyUnavailable,
    #[error("cliproxy request refused: only GET of the auth-files path is allowed")]
    RequestRefused,
    #[error("cliproxy connection failed")]
    Transport,
    #[error("cliproxy request timed out")]
    Timeout,
    #[error("cliproxy answered with HTTP status {0}")]
    Status(u16),
    #[error("cliproxy response body exceeds {limit} bytes")]
    BodyTooLarge { limit: usize },
    #[error("cliproxy response is not a valid auth-files document")]
    InvalidResponse,
}

/// A validated management endpoint; the URI is always `{base}/v0/management/auth-files`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliProxyEndpoint {
    uri: Uri,
}

impl CliProxyEndpoint {
    /// Applies the Local /v1 route policy (`route_uri`): https, or http on a loopback IP literal, with no userinfo, query or fragment.
    pub fn parse(base_url: &str) -> Result<Self, CliProxyError> {
        if base_url.len() > MAX_BASE_URL_BYTES {
            return Err(CliProxyError::InvalidBaseUrl);
        }
        let probe = route_uri(base_url, "auth-files").map_err(|_| CliProxyError::InvalidBaseUrl)?;
        let (Some(scheme), Some(authority)) = (probe.scheme_str(), probe.authority()) else {
            return Err(CliProxyError::InvalidBaseUrl);
        };
        let prefix = probe
            .path()
            .strip_suffix("/v1/auth-files")
            .ok_or(CliProxyError::InvalidBaseUrl)?;
        let uri = format!("{scheme}://{authority}{prefix}{MANAGEMENT_AUTH_FILES_PATH}")
            .parse()
            .map_err(|_| CliProxyError::InvalidBaseUrl)?;
        Ok(Self { uri })
    }

    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    /// The proxy's identity, the full canonical base `scheme://host:port/prefix`: lowercase scheme and host, explicit port, no trailing slash.
    pub fn origin(&self) -> String {
        let scheme = self
            .uri
            .scheme_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let host = self.uri.host().unwrap_or_default().to_ascii_lowercase();
        let port = self
            .uri
            .port_u16()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        let prefix = self
            .uri
            .path()
            .strip_suffix(MANAGEMENT_AUTH_FILES_PATH)
            .unwrap_or_default();
        format!("{scheme}://{host}:{port}{prefix}")
    }
}

/// Seconds since the Unix epoch, read from a JSON number or an RFC 3339 string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochSecs(pub i64);

impl<'de> Deserialize<'de> for EpochSecs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(f64),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Number(secs) if secs.is_finite() => Ok(Self(secs.floor() as i64)),
            Raw::Text(text) => chrono::DateTime::parse_from_rfc3339(&text)
                .map(|at| Self(at.timestamp()))
                .map_err(|_| serde::de::Error::custom("invalid timestamp")),
            Raw::Number(_) => Err(serde::de::Error::custom("invalid timestamp")),
        }
    }
}

fn redacted<T>(value: &Option<T>) -> &'static str {
    if value.is_some() {
        "<redacted>"
    } else {
        "None"
    }
}

/// One Anthropic rate-limit window; `Debug` omits the response text.
#[derive(Clone, PartialEq, Deserialize)]
pub struct QuotaSignal {
    #[serde(rename = "Utilization", alias = "utilization")]
    pub utilization: Option<f64>,
    #[serde(rename = "Reset", alias = "reset")]
    pub reset: Option<EpochSecs>,
    #[serde(rename = "Status", alias = "status")]
    pub status: Option<String>,
    #[serde(
        rename = "Overage-Status",
        alias = "overage_status",
        alias = "overage-status"
    )]
    pub overage_status: Option<String>,
}

impl fmt::Debug for QuotaSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuotaSignal")
            .field("utilization", &self.utilization)
            .field("reset", &self.reset)
            .field("status", &redacted(&self.status))
            .field("overage_status", &redacted(&self.overage_status))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QuotaSignals {
    #[serde(rename = "5h")]
    pub five_hour: Option<QuotaSignal>,
    #[serde(rename = "7d")]
    pub seven_day: Option<QuotaSignal>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Quota {
    pub signals: Option<QuotaSignals>,
}

/// One cooldown; `Debug` omits the scope and reason text.
#[derive(Clone, PartialEq, Deserialize)]
pub struct Cooldown {
    pub scope: Option<String>,
    pub reason: Option<String>,
    pub retry_at: Option<EpochSecs>,
    pub remaining_seconds: Option<f64>,
}

impl fmt::Debug for Cooldown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cooldown")
            .field("scope", &redacted(&self.scope))
            .field("reason", &redacted(&self.reason))
            .field("retry_at", &self.retry_at)
            .field("remaining_seconds", &self.remaining_seconds)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawAuthFile {
    auth_index: String,
    provider: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    email: Option<String>,
    label: Option<String>,
    status: Option<String>,
    #[serde(default)]
    disabled: bool,
    quota: Option<Quota>,
    #[serde(default)]
    cooldowns: Vec<Cooldown>,
}

/// One credential CLIProxy holds; `Debug` prints provider, status and counts, never the identity.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(try_from = "RawAuthFile")]
pub struct AuthFile {
    pub auth_index: String,
    pub provider: String,
    pub email: Option<String>,
    pub label: Option<String>,
    pub status: Option<String>,
    pub disabled: bool,
    pub quota: Option<Quota>,
    pub cooldowns: Vec<Cooldown>,
}

impl fmt::Debug for AuthFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFile")
            .field("auth_index", &"<redacted>")
            .field("provider", &known(&self.provider, PROVIDERS))
            .field("email", &redacted(&self.email))
            .field("label", &redacted(&self.label))
            .field(
                "status",
                &self.status.as_deref().map(|s| known(s, STATUSES)),
            )
            .field("disabled", &self.disabled)
            .field("quota", &self.quota.is_some())
            .field("cooldowns", &self.cooldowns.len())
            .finish()
    }
}

const PROVIDERS: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "gemini-cli",
    "vertex",
    "aistudio",
    "qwen",
    "iflow",
    "antigravity",
];
const STATUSES: &[&str] = &[
    "active",
    "pending",
    "refreshing",
    "error",
    "disabled",
    "unknown",
];

/// A response string as one of `known`, or `<other>`, so `Debug` never echoes response text.
fn known(value: &str, known: &[&'static str]) -> &'static str {
    known
        .iter()
        .find(|k| k.eq_ignore_ascii_case(value))
        .copied()
        .unwrap_or("<other>")
}

impl TryFrom<RawAuthFile> for AuthFile {
    type Error = &'static str;

    fn try_from(raw: RawAuthFile) -> Result<Self, Self::Error> {
        let provider = raw
            .provider
            .or(raw.kind)
            .ok_or("auth file has no provider")?;
        Ok(Self {
            auth_index: raw.auth_index,
            provider,
            email: raw.email,
            label: raw.label,
            status: raw.status,
            disabled: raw.disabled,
            quota: raw.quota,
            cooldowns: raw.cooldowns,
        })
    }
}

impl AuthFile {
    /// The account label: the email, else the label, else the auth index.
    pub fn account_label(&self) -> &str {
        self.email
            .as_deref()
            .or(self.label.as_deref())
            .unwrap_or(&self.auth_index)
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled || self.status.as_deref() == Some("disabled")
    }

    /// Extracts real 5h/7d quota window samples from this auth file's CLIProxy signals (never fabricates).
    pub fn quota_window_samples(
        &self,
        measured_at: chrono::DateTime<chrono::Utc>,
    ) -> Vec<QuotaWindowSample> {
        let Some(signals) = self.quota.as_ref().and_then(|quota| quota.signals.as_ref()) else {
            return Vec::new();
        };
        [
            ("five_hour", signals.five_hour.as_ref()),
            ("seven_day", signals.seven_day.as_ref()),
        ]
        .into_iter()
        .filter_map(|(window_key, signal)| {
            let signal = signal?;
            let exhausted = signal.status.as_deref().is_some_and(|status| {
                ["rejected", "exhausted", "rate_limited"]
                    .iter()
                    .any(|exhausted| exhausted.eq_ignore_ascii_case(status))
            });
            let used_fraction = match signal.utilization.filter(|u| u.is_finite() && *u >= 0.0) {
                Some(utilization) => utilization.min(1.0),
                None if exhausted => 1.0,
                None => return None,
            };
            Some(QuotaWindowSample {
                window_key: window_key.to_owned(),
                used_fraction,
                resets_at: signal
                    .reset
                    .and_then(|EpochSecs(secs)| chrono::DateTime::from_timestamp(secs, 0)),
                measured_at,
            })
        })
        .collect()
    }
}

/// The auth files of one read, the endpoint origin they came from and the caller's clock before the request; `Debug` prints only the count.
#[derive(Clone, PartialEq)]
pub struct AuthFileSnapshot {
    origin: String,
    request_started_at_ms: i64,
    pub files: Vec<AuthFile>,
}

impl fmt::Debug for AuthFileSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFileSnapshot")
            .field("origin", &self.origin)
            .field("request_started_at_ms", &self.request_started_at_ms)
            .field("files", &self.files.len())
            .finish()
    }
}

/// Parses an auth-files body: `{"files": [...]}` or a bare array; a wrong field type rejects the whole document.
pub fn parse_auth_files(body: &[u8]) -> Result<Vec<AuthFile>, CliProxyError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Document {
        Wrapped { files: Vec<AuthFile> },
        Bare(Vec<AuthFile>),
    }
    match serde_json::from_slice(body) {
        Ok(Document::Wrapped { files } | Document::Bare(files)) => Ok(files),
        Err(_) => Err(CliProxyError::InvalidResponse),
    }
}

impl Cooldown {
    /// Running at `now`: `retry_at` is authoritative; `remaining_seconds` counts from the request start (Unix ms).
    fn is_active(&self, request_started_at_ms: i64, now: i64) -> bool {
        match (self.retry_at, self.remaining_seconds) {
            (Some(EpochSecs(retry_at)), _) => retry_at > now,
            (None, Some(remaining)) => {
                remaining > 0.0 && (request_started_at_ms as f64 / 1000.0 + remaining) > now as f64
            }
            (None, None) => false,
        }
    }
}

impl AuthFileSnapshot {
    /// `origin` is `CliProxyEndpoint::origin()` of the endpoint the files were read from.
    pub(crate) fn new(origin: String, request_started_at_ms: i64, files: Vec<AuthFile>) -> Self {
        Self {
            origin,
            request_started_at_ms,
            files,
        }
    }

    /// The canonical `scheme://host:port` this snapshot was read from.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The caller's clock reading (Unix ms) taken before the request was sent.
    pub fn request_started_at_ms(&self) -> i64 {
        self.request_started_at_ms
    }

    /// Whether the file with exactly this `auth_index` under `provider` is disabled; `None` when there is no match or more than one.
    pub fn auth_index_disabled(&self, provider: &str, auth_index: &str) -> Option<bool> {
        let mut matches = self.files.iter().filter(|file| {
            file.auth_index == auth_index && file.provider.eq_ignore_ascii_case(provider)
        });
        let file = matches.next()?;
        matches.next().is_none().then(|| file.is_disabled())
    }

    /// Whether the enabled file with exactly this `auth_index` under `provider` has a cooldown running at `now` (Unix seconds); `None` when there is no enabled match or more than one.
    pub fn auth_index_in_cooldown(
        &self,
        provider: &str,
        auth_index: &str,
        now: i64,
    ) -> Option<bool> {
        let mut matches = self.files.iter().filter(|file| {
            file.auth_index == auth_index
                && file.provider.eq_ignore_ascii_case(provider)
                && !file.is_disabled()
        });
        let file = matches.next()?;
        matches.next().is_none().then(|| {
            file.cooldowns
                .iter()
                .any(|cooldown| cooldown.is_active(self.request_started_at_ms, now))
        })
    }

    /// True when `provider` has at least one enabled account and every enabled one has a cooldown (of any scope) running at `now` (Unix seconds).
    pub fn all_in_cooldown(&self, provider: &str, now: i64) -> bool {
        let mut enabled = self
            .files
            .iter()
            .filter(|file| file.provider.eq_ignore_ascii_case(provider) && !file.is_disabled())
            .peekable();
        enabled.peek().is_some()
            && enabled.all(|file| {
                file.cooldowns
                    .iter()
                    .any(|cooldown| cooldown.is_active(self.request_started_at_ms, now))
            })
    }
}

/// The latest auth-files snapshot per `(state_dir, origin)`, so routing can read cooldowns without a request.
#[derive(Default)]
pub struct CliProxySnapshotCache {
    snapshots: Mutex<HashMap<(PathBuf, String), AuthFileSnapshot>>,
}

/// The process-wide snapshot cache.
pub fn snapshot_cache() -> &'static CliProxySnapshotCache {
    static CACHE: OnceLock<CliProxySnapshotCache> = OnceLock::new();
    CACHE.get_or_init(CliProxySnapshotCache::default)
}

/// The map key of a state dir: symlinked and relative spellings of one directory share a key.
pub fn cache_dir_key(state_dir: &Path) -> PathBuf {
    std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf())
}

impl CliProxySnapshotCache {
    /// Replaces the cached snapshot for `snapshot`'s origin unless the cached one was read later.
    pub fn record(&self, state_dir: &Path, snapshot: AuthFileSnapshot) {
        let key = (cache_dir_key(state_dir), snapshot.origin.clone());
        let mut snapshots = self.snapshots.lock();
        if snapshots
            .get(&key)
            .is_none_or(|cached| cached.request_started_at_ms <= snapshot.request_started_at_ms)
        {
            snapshots.insert(key, snapshot);
        }
    }

    pub fn get(&self, state_dir: &Path, origin: &str) -> Option<AuthFileSnapshot> {
        let key = (cache_dir_key(state_dir), origin.to_owned());
        self.snapshots.lock().get(&key).cloned()
    }

    pub fn clear_state_dir(&self, state_dir: &Path) {
        let key = cache_dir_key(state_dir);
        self.snapshots.lock().retain(|(dir, _), _| *dir != key);
    }

    /// True when the cached snapshot for `(state_dir, origin)` shows every enabled `provider` account in cooldown, or `auth_index`'s own account; false without a snapshot or once the cooldowns expired.
    pub fn is_origin_in_cooldown(
        &self,
        state_dir: &Path,
        origin: &str,
        provider: &str,
        auth_index: Option<&str>,
        now_secs: i64,
    ) -> bool {
        let key = (cache_dir_key(state_dir), origin.to_owned());
        let snapshots = self.snapshots.lock();
        let Some(snapshot) = snapshots.get(&key) else {
            return false;
        };
        snapshot.all_in_cooldown(provider, now_secs)
            || auth_index.is_some_and(|index| {
                snapshot.auth_index_in_cooldown(provider, index, now_secs) == Some(true)
            })
    }
}

/// The one request builder: refuses anything but a GET of the auth-files path, and sets the fixed User-Agent.
pub fn build_request(
    method: &Method,
    uri: &Uri,
    management_key: &str,
) -> Result<Request<Empty<Bytes>>, CliProxyError> {
    let path = uri.path();
    if method != Method::GET
        || uri.query().is_some()
        || !path.ends_with(MANAGEMENT_AUTH_FILES_PATH)
        || path.contains("api-call")
    {
        return Err(CliProxyError::RequestRefused);
    }
    let bearer = Zeroizing::new(format!("Bearer {management_key}"));
    let mut authorization =
        HeaderValue::from_str(&bearer).map_err(|_| CliProxyError::InvalidManagementKey)?;
    authorization.set_sensitive(true);
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(USER_AGENT, CLIENT_USER_AGENT)
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, authorization)
        .body(Empty::new())
        .map_err(|_| CliProxyError::RequestRefused)
}

async fn read_capped<B>(mut body: B, max: usize) -> Result<Vec<u8>, CliProxyError>
where
    B: Body<Data = Bytes> + Unpin,
{
    let mut collected = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| CliProxyError::Transport)?;
        if let Some(data) = frame.data_ref() {
            if collected.len() + data.len() > max {
                return Err(CliProxyError::BodyTooLarge { limit: max });
            }
            collected.extend_from_slice(data);
        }
    }
    Ok(collected)
}

type HttpClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// Reads `GET {base}/v0/management/auth-files` and nothing else.
pub struct CliProxyClient {
    http: HttpClient,
    endpoint: CliProxyEndpoint,
    management_key: Zeroizing<String>,
    limits: CliProxyLimits,
}

impl fmt::Debug for CliProxyClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliProxyClient")
            .field("endpoint", &self.endpoint)
            .field("management_key", &"<redacted>")
            .field("limits", &self.limits)
            .finish()
    }
}

impl CliProxyClient {
    pub fn new(
        base_url: &str,
        management_key: Zeroizing<String>,
        limits: CliProxyLimits,
    ) -> Result<Self, CliProxyError> {
        let endpoint = CliProxyEndpoint::parse(base_url)?;
        let limits = limits.clamped();
        let (tls, _) = tls_client_config(&[]);
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(limits.connect_timeout));
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        let http = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_max_idle_per_host(0)
            .build(connector);
        Ok(Self {
            http,
            endpoint,
            management_key,
            limits,
        })
    }

    /// The limits in force after clamping to the defaults.
    pub fn limits(&self) -> CliProxyLimits {
        self.limits
    }

    pub fn endpoint(&self) -> &CliProxyEndpoint {
        &self.endpoint
    }

    /// One bounded GET; redirects are not followed, so the key never leaves the configured host.
    /// `request_started_at_ms` is the daemon clock read before this call sends anything.
    pub async fn fetch_auth_files(
        &self,
        request_started_at_ms: i64,
    ) -> Result<AuthFileSnapshot, CliProxyError> {
        Ok(AuthFileSnapshot::new(
            self.endpoint.origin(),
            request_started_at_ms,
            self.auth_files().await?,
        ))
    }

    async fn auth_files(&self) -> Result<Vec<AuthFile>, CliProxyError> {
        let request = build_request(&Method::GET, self.endpoint.uri(), &self.management_key)?;
        let max = self.limits.max_body_bytes;
        let read = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|_| CliProxyError::Transport)?;
            let status = response.status();
            if !status.is_success() {
                return Err(CliProxyError::Status(status.as_u16()));
            }
            let declared = response.body().size_hint().exact();
            if declared.is_some_and(|length| length > max as u64) {
                return Err(CliProxyError::BodyTooLarge { limit: max });
            }
            read_capped(response.into_body(), max).await
        };
        let body = tokio::time::timeout(self.limits.total_timeout, read)
            .await
            .map_err(|_| CliProxyError::Timeout)??;
        parse_auth_files(&body)
    }
}

/// Reads one CLIProxy's auth files; the account pool calls it itself whenever it needs proof.
pub trait ProxyReader: Send + Sync {
    fn auth_files<'a>(
        &'a self,
        base_url: &'a str,
        secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>>;
}

/// The production reader: the management key is the host `SecretVault` entry the row's `secret_ref` names.
pub struct VaultProxyReader {
    vault: Arc<dyn SecretVault>,
    limits: CliProxyLimits,
}

impl VaultProxyReader {
    pub fn new(vault: Arc<dyn SecretVault>, limits: CliProxyLimits) -> Self {
        Self { vault, limits }
    }
}

impl ProxyReader for VaultProxyReader {
    fn auth_files<'a>(
        &'a self,
        base_url: &'a str,
        secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async move {
            let key = secret_key(secret_ref).ok_or(CliProxyError::ManagementKeyUnavailable)?;
            let secret = self
                .vault
                .get(key)
                .await
                .ok()
                .flatten()
                .ok_or(CliProxyError::ManagementKeyUnavailable)?;
            let key =
                std::str::from_utf8(&secret).map_err(|_| CliProxyError::InvalidManagementKey)?;
            CliProxyClient::new(base_url, Zeroizing::new(key.to_owned()), self.limits)?
                .auth_files()
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use parking_lot::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    const KEY: &str = "sk-mgmt-super-secret-key";
    const STARTED_MS: i64 = 1_780_000_000_123;

    const SAMPLE: &str = r#"{"files":[
      {"auth_index":"a1","provider":"claude","type":"claude","email":"a@example.com","status":"active",
       "quota":{"signals":{
         "5h":{"Utilization":0.42,"Reset":1800000000,"Status":"allowed","Overage-Status":"rejected"},
         "7d":{"Utilization":0.9,"Reset":"2027-01-01T00:00:00Z","Status":"allowed_warning","Overage-Status":"allowed"}}},
       "cooldowns":[{"scope":"model:opus","reason":"rate_limit","retry_at":"2027-01-01T00:00:00Z","remaining_seconds":120.5}]},
      {"auth_index":"b2","type":"claude","label":"work","disabled":true}
    ]}"#;

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        target: String,
        user_agent: Option<String>,
        authorization: Option<String>,
    }

    #[derive(Clone)]
    enum Reply {
        Body(String),
        Status(u16, &'static str),
        Redirect(&'static str),
        Hang,
        DeclaredLength(usize),
        Stream { total: usize },
    }

    struct Stub {
        base: String,
        seen: Arc<Mutex<Vec<Recorded>>>,
        streamed: Arc<AtomicUsize>,
    }

    async fn read_head(socket: &mut TcpStream) -> Option<String> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).await.ok()? == 0 {
                return None;
            }
            head.push(byte[0]);
        }
        String::from_utf8(head).ok()
    }

    fn header(head: &str, name: &str) -> Option<String> {
        head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    }

    async fn stub(reply: Reply) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let streamed = Arc::new(AtomicUsize::new(0));
        let (seen_task, streamed_task) = (seen.clone(), streamed.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (seen, streamed, reply) =
                    (seen_task.clone(), streamed_task.clone(), reply.clone());
                tokio::spawn(async move {
                    let Some(head) = read_head(&mut socket).await else {
                        return;
                    };
                    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
                    seen.lock().push(Recorded {
                        method: request_line.next().unwrap_or_default().to_owned(),
                        target: request_line.next().unwrap_or_default().to_owned(),
                        user_agent: header(&head, "user-agent"),
                        authorization: header(&head, "authorization"),
                    });
                    match reply {
                        Reply::Body(body) => {
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                        }
                        Reply::Status(code, body) => {
                            let response = format!(
                                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                        }
                        Reply::Redirect(location) => {
                            let response = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                        }
                        Reply::Hang => std::future::pending::<()>().await,
                        Reply::DeclaredLength(length) => {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            std::future::pending::<()>().await
                        }
                        Reply::Stream { total } => {
                            let _ = socket
                                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                                .await;
                            let chunk = [b'x'; 16 * 1024];
                            while streamed.load(Ordering::SeqCst) < total {
                                if socket.write_all(&chunk).await.is_err() {
                                    return;
                                }
                                streamed.fetch_add(chunk.len(), Ordering::SeqCst);
                            }
                        }
                    }
                });
            }
        });
        Stub {
            base,
            seen,
            streamed,
        }
    }

    fn client(base: &str, limits: CliProxyLimits) -> CliProxyClient {
        CliProxyClient::new(base, Zeroizing::new(KEY.to_owned()), limits).expect("client")
    }

    fn fast() -> CliProxyLimits {
        CliProxyLimits {
            connect_timeout: Duration::from_secs(2),
            total_timeout: Duration::from_secs(5),
            max_body_bytes: 64 * 1024,
        }
    }

    #[test]
    fn parses_quota_signals_and_cooldowns() {
        let files = parse_auth_files(SAMPLE.as_bytes()).expect("parse");
        assert_eq!(files.len(), 2);
        let first = &files[0];
        assert_eq!(first.auth_index, "a1");
        assert_eq!(first.provider, "claude");
        assert_eq!(first.account_label(), "a@example.com");
        let signals = first
            .quota
            .as_ref()
            .and_then(|q| q.signals.as_ref())
            .expect("signals");
        let five = signals.five_hour.as_ref().expect("5h");
        assert_eq!(five.utilization, Some(0.42));
        assert_eq!(five.reset, Some(EpochSecs(1_800_000_000)));
        assert_eq!(five.status.as_deref(), Some("allowed"));
        assert_eq!(five.overage_status.as_deref(), Some("rejected"));
        let seven = signals.seven_day.as_ref().expect("7d");
        assert_eq!(seven.reset, Some(EpochSecs(1_798_761_600)));
        assert_eq!(seven.overage_status.as_deref(), Some("allowed"));
        let cooldown = &first.cooldowns[0];
        assert_eq!(cooldown.scope.as_deref(), Some("model:opus"));
        assert_eq!(cooldown.reason.as_deref(), Some("rate_limit"));
        assert_eq!(cooldown.retry_at, Some(EpochSecs(1_798_761_600)));
        assert_eq!(cooldown.remaining_seconds, Some(120.5));
        let second = &files[1];
        assert_eq!(second.provider, "claude", "falls back to `type`");
        assert_eq!(second.account_label(), "work");
        assert!(second.is_disabled());
        assert!(second.quota.is_none() && second.cooldowns.is_empty());
    }

    #[test]
    fn parsing_is_lenient_about_missing_fields_and_strict_about_types() {
        let bare = br#"[{"auth_index":"x","provider":"codex"}]"#;
        let files = parse_auth_files(bare).expect("bare array with only required fields");
        assert_eq!(files[0].account_label(), "x");
        assert!(!files[0].is_disabled());
        for bad in [
            &br#"{"files":[{"auth_index":7,"provider":"claude"}]}"#[..],
            br#"{"files":[{"auth_index":"x"}]}"#,
            br#"{"files":[{"auth_index":"x","provider":"c","disabled":"yes"}]}"#,
            br#"{"files":[{"auth_index":"x","provider":"c","quota":{"signals":{"5h":{"Utilization":"high"}}}}]}"#,
            br#"{"files":[{"auth_index":"x","provider":"c","cooldowns":[{"retry_at":"soon"}]}]}"#,
            b"not json",
        ] {
            assert_eq!(parse_auth_files(bad), Err(CliProxyError::InvalidResponse));
        }
    }

    fn snapshot(json: &str) -> AuthFileSnapshot {
        AuthFileSnapshot::new(
            "https://proxy.example.com:443".into(),
            1_000_000,
            parse_auth_files(json.as_bytes()).expect("parse"),
        )
    }

    #[test]
    fn all_in_cooldown_requires_every_enabled_account_of_the_provider() {
        let both = snapshot(
            r#"[{"auth_index":"a","provider":"claude","cooldowns":[{"retry_at":2000}]},
                {"auth_index":"b","provider":"claude","cooldowns":[{"remaining_seconds":500}]},
                {"auth_index":"c","provider":"claude","disabled":true},
                {"auth_index":"d","provider":"codex"}]"#,
        );
        assert!(both.all_in_cooldown("claude", 1_200));
        assert!(
            both.all_in_cooldown("CLAUDE", 1_200),
            "provider match ignores case"
        );
        assert!(
            !both.all_in_cooldown("claude", 1_600),
            "b's remaining_seconds ran out at 1500"
        );
        assert!(
            !both.all_in_cooldown("claude", 2_000),
            "retry_at is exclusive"
        );
        assert!(!both.all_in_cooldown("codex", 1_200), "d has no cooldown");
        assert!(
            !both.all_in_cooldown("opencode", 1_200),
            "no accounts is not a cooldown"
        );
        let only_disabled = snapshot(r#"[{"auth_index":"c","provider":"claude","disabled":true}]"#);
        assert!(!only_disabled.all_in_cooldown("claude", 1_200));
    }

    #[test]
    fn quota_window_samples_use_real_signals_only() {
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let files = snapshot(
            r#"[{"auth_index":"a","provider":"claude","quota":{"signals":{
                  "5h":{"Utilization":0.42,"Reset":1800000000},
                  "7d":{"Status":"rejected","Reset":"2027-01-01T00:00:00Z"}}}},
                {"auth_index":"b","provider":"claude","quota":{"signals":{
                  "5h":{"Status":"allowed"},"7d":{"Utilization":7.5}}}},
                {"auth_index":"c","provider":"claude"}]"#,
        )
        .files;
        let a = files[0].quota_window_samples(at);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].window_key, "five_hour");
        assert_eq!(a[0].used_fraction, 0.42);
        assert_eq!(
            a[0].resets_at,
            chrono::DateTime::from_timestamp(1_800_000_000, 0)
        );
        assert_eq!(a[0].measured_at, at);
        assert_eq!(a[1].window_key, "seven_day");
        assert_eq!(
            a[1].used_fraction, 1.0,
            "rejected without utilization is full"
        );
        assert_eq!(
            a[1].resets_at,
            chrono::DateTime::from_timestamp(1_798_761_600, 0)
        );
        let b = files[1].quota_window_samples(at);
        assert_eq!(b.len(), 1, "allowed without utilization is omitted");
        assert_eq!(b[0].window_key, "seven_day");
        assert_eq!(b[0].used_fraction, 1.0, "utilization clamps to 1.0");
        assert!(files[2].quota_window_samples(at).is_empty());
    }

    #[test]
    fn auth_index_in_cooldown_needs_one_enabled_match() {
        let snap = snapshot(
            r#"[{"auth_index":"a","provider":"claude","cooldowns":[{"retry_at":2000}]},
                {"auth_index":"b","provider":"claude"},
                {"auth_index":"c","provider":"claude","disabled":true,"cooldowns":[{"retry_at":2000}]},
                {"auth_index":"d","provider":"claude"},{"auth_index":"d","provider":"claude"}]"#,
        );
        assert_eq!(
            snap.auth_index_in_cooldown("claude", "a", 1_200),
            Some(true)
        );
        assert_eq!(
            snap.auth_index_in_cooldown("CLAUDE", "a", 2_000),
            Some(false)
        );
        assert_eq!(
            snap.auth_index_in_cooldown("claude", "b", 1_200),
            Some(false)
        );
        assert_eq!(snap.auth_index_in_cooldown("claude", "c", 1_200), None);
        assert_eq!(snap.auth_index_in_cooldown("claude", "d", 1_200), None);
        assert_eq!(snap.auth_index_in_cooldown("claude", "zz", 1_200), None);
        assert_eq!(snap.auth_index_in_cooldown("codex", "a", 1_200), None);
    }

    #[test]
    fn snapshot_cache_reports_cooldown_until_it_expires() {
        let cache = CliProxySnapshotCache::default();
        let dir = Path::new("/state/one");
        let origin = "https://proxy.example.com:443";
        assert!(!cache.is_origin_in_cooldown(dir, origin, "claude", None, 1_200));
        cache.record(
            dir,
            snapshot(
                r#"[{"auth_index":"a","provider":"claude","cooldowns":[{"retry_at":2000}]},
                    {"auth_index":"b","provider":"claude"}]"#,
            ),
        );
        assert!(cache.get(dir, origin).is_some());
        assert!(!cache.is_origin_in_cooldown(dir, origin, "claude", None, 1_200));
        assert!(cache.is_origin_in_cooldown(dir, origin, "claude", Some("a"), 1_200));
        assert!(!cache.is_origin_in_cooldown(dir, origin, "claude", Some("b"), 1_200));
        assert!(!cache.is_origin_in_cooldown(dir, origin, "claude", Some("a"), 2_000));
        assert!(!cache.is_origin_in_cooldown(
            Path::new("/state/two"),
            origin,
            "claude",
            Some("a"),
            1_200
        ));
        cache.record(
            dir,
            snapshot(r#"[{"auth_index":"a","provider":"claude","cooldowns":[{"retry_at":3000}]}]"#),
        );
        assert!(cache.is_origin_in_cooldown(dir, origin, "claude", None, 2_500));
        cache.clear_state_dir(dir);
        assert!(cache.get(dir, origin).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_cache_matches_across_a_symlinked_state_dir() {
        let root = std::env::temp_dir().join(format!("akort-cache-key-{}", std::process::id()));
        let real = root.join("real");
        let link = root.join("link");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&real).expect("create state dir");
        std::os::unix::fs::symlink(&real, &link).expect("symlink state dir");
        let origin = "https://proxy.example.com:443";
        let cache = CliProxySnapshotCache::default();
        cache.record(
            &real,
            snapshot(r#"[{"auth_index":"a","provider":"claude","cooldowns":[{"retry_at":2000}]}]"#),
        );
        assert!(cache.get(&link, origin).is_some());
        assert!(cache.is_origin_in_cooldown(&link, origin, "claude", Some("a"), 1_200));
        cache.clear_state_dir(&link);
        assert!(cache.get(&real, origin).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn limits_can_only_be_lowered_below_the_defaults() {
        let huge = CliProxyLimits {
            connect_timeout: Duration::from_secs(3600),
            total_timeout: Duration::from_secs(3600),
            max_body_bytes: usize::MAX,
        };
        let client = client("https://proxy.example.com", huge);
        assert_eq!(client.limits(), CliProxyLimits::default());
        let mixed = CliProxyLimits {
            max_body_bytes: 10 * MAX_BODY_BYTES,
            ..fast()
        };
        let limits = self::client("https://proxy.example.com", mixed).limits();
        assert_eq!(limits.max_body_bytes, MAX_BODY_BYTES);
        assert_eq!(
            limits.total_timeout,
            fast().total_timeout,
            "a lower value is kept"
        );
        assert_eq!(limits.connect_timeout, fast().connect_timeout);
    }

    #[test]
    fn debug_output_omits_response_derived_free_text() {
        let json = r#"{"files":[{"auth_index":"IDX-7f3a","provider":"claude","email":"victim@example.org",
          "label":"LABEL-TEXT","status":"active",
          "quota":{"signals":{"5h":{"Utilization":0.5,"Status":"STATUS-TEXT","Overage-Status":"OVERAGE-TEXT"}}},
          "cooldowns":[{"scope":"SCOPE-TEXT","reason":"REASON-TEXT","retry_at":2000}]},
          {"auth_index":"x","provider":"PROVIDER-TEXT","status":"FILESTATUS-TEXT"}]}"#;
        let snapshot = snapshot(json);
        let (file, odd) = (&snapshot.files[0], &snapshot.files[1]);
        let signal = file.quota.as_ref().unwrap().signals.as_ref().unwrap();
        let shown = format!(
            "{snapshot:?} {file:?} {odd:?} {:?} {:?} {:?}",
            file.cooldowns[0], file.quota, signal.five_hour
        );
        for secret in [
            "victim",
            "example.org",
            "LABEL-TEXT",
            "REASON-TEXT",
            "SCOPE-TEXT",
            "STATUS-TEXT",
            "OVERAGE-TEXT",
            "IDX-7f3a",
            "PROVIDER-TEXT",
            "FILESTATUS-TEXT",
        ] {
            assert!(!shown.contains(secret), "{secret} leaked: {shown}");
        }
        assert!(format!("{odd:?}").contains("<other>"));
        assert!(format!("{file:?}").contains("claude") && format!("{file:?}").contains("active"));
        assert!(format!("{snapshot:?}").contains("files: 2"));
    }

    #[test]
    fn auth_index_disabled_is_an_exact_provider_scoped_match() {
        let snap = snapshot(
            r#"[{"auth_index":"i1","provider":"claude","email":"a@x.io","disabled":true},
                {"auth_index":"i2","provider":"claude","email":"i1","status":"disabled"},
                {"auth_index":"i3","provider":"claude","label":"i1"},
                {"auth_index":"i4","provider":"codex","disabled":true},
                {"auth_index":"dup","provider":"claude","disabled":true},
                {"auth_index":"dup","provider":"claude"},
                {"auth_index":"shared","provider":"claude","disabled":true},
                {"auth_index":"shared","provider":"codex"}]"#,
        );
        assert_eq!(snap.auth_index_disabled("claude", "i1"), Some(true));
        assert_eq!(snap.auth_index_disabled("CLAUDE", "i3"), Some(false));
        assert_eq!(
            snap.auth_index_disabled("claude", "I1"),
            None,
            "exact, case-sensitive"
        );
        assert_eq!(
            snap.auth_index_disabled("claude", "a@x.io"),
            None,
            "an email is not an auth_index"
        );
        assert_eq!(
            snap.auth_index_disabled("codex", "i1"),
            None,
            "other provider's index"
        );
        assert_eq!(
            snap.auth_index_disabled("claude", "i4"),
            None,
            "i4 belongs to codex"
        );
        assert_eq!(snap.auth_index_disabled("codex", "i4"), Some(true));
        assert_eq!(
            snap.auth_index_disabled("claude", "dup"),
            None,
            "duplicates are ambiguous"
        );
        assert_eq!(snap.auth_index_disabled("claude", "shared"), Some(true));
        assert_eq!(snap.auth_index_disabled("codex", "shared"), Some(false));
        assert_eq!(snap.auth_index_disabled("claude", "missing"), None);
    }

    #[test]
    fn email_equal_to_another_accounts_auth_index_does_not_match_it() {
        let snap = snapshot(
            r#"[{"auth_index":"real","provider":"claude"},
                {"auth_index":"other","provider":"claude","email":"real","disabled":true}]"#,
        );
        assert_eq!(snap.auth_index_disabled("claude", "real"), Some(false));
        assert_eq!(snap.auth_index_disabled("claude", "other"), Some(true));
    }

    #[test]
    fn origin_is_the_full_canonical_base_so_rows_compare_equal() {
        let origin = |base: &str| CliProxyEndpoint::parse(base).expect(base).origin();
        assert_eq!(
            origin("https://Proxy.Example.COM"),
            "https://proxy.example.com:443"
        );
        assert_eq!(
            origin("https://proxy.example.com:443/"),
            origin("HTTPS://PROXY.example.com"),
            "default port, host case and a trailing slash do not matter"
        );
        assert_eq!(
            origin("HTTPS://PROXY.example.com/gw/"),
            "https://proxy.example.com:443/gw"
        );
        assert_ne!(
            origin("https://proxy.example.com/proxy-a"),
            origin("https://proxy.example.com/proxy-b"),
            "two proxies behind one host are different identities"
        );
        assert_ne!(
            origin("https://proxy.example.com/gw"),
            origin("https://proxy.example.com")
        );
        assert_eq!(origin("http://127.0.0.1"), "http://127.0.0.1:80");
        assert_eq!(origin("http://127.0.0.1:8317/x"), "http://127.0.0.1:8317/x");
        assert_eq!(origin("http://[::1]:8317"), "http://[::1]:8317");
        assert_ne!(
            origin("https://proxy.example.com:8443"),
            origin("https://proxy.example.com")
        );
        let snap = snapshot("[]");
        assert_eq!(snap.origin(), origin("https://proxy.example.com"));
        assert_eq!(snap.request_started_at_ms(), 1_000_000);
    }

    #[test]
    fn request_builder_accepts_only_a_get_of_the_auth_files_path() {
        let ok: Uri = "https://proxy.example.com/v0/management/auth-files"
            .parse()
            .unwrap();
        let request = build_request(&Method::GET, &ok, KEY).expect("get is allowed");
        assert_eq!(request.method(), Method::GET);
        assert_eq!(request.headers()[USER_AGENT], CLIENT_USER_AGENT);
        assert_eq!(
            request.headers()[AUTHORIZATION],
            format!("Bearer {KEY}").as_str()
        );
        assert!(request.headers()[AUTHORIZATION].is_sensitive());
        assert!(CLIENT_USER_AGENT.starts_with("akort/") && !CLIENT_USER_AGENT.contains("claude"));

        let prefixed: Uri = "https://h.example/gateway/v0/management/auth-files"
            .parse()
            .unwrap();
        assert!(
            build_request(&Method::GET, &prefixed, KEY).is_ok(),
            "a path prefix is fine"
        );

        for method in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::HEAD,
        ] {
            assert_eq!(
                build_request(&method, &ok, KEY).map(|_| ()),
                Err(CliProxyError::RequestRefused),
                "{method}"
            );
        }
        for path in [
            "https://h.example/v0/management/api-call",
            "https://h.example/v0/management/auth-files/status",
            "https://h.example/v0/management/auth-files?x=1",
            "https://h.example/v0/management/api-call/v0/management/auth-files",
            "https://h.example/v1/chat/completions",
            "https://h.example/",
        ] {
            let uri: Uri = path.parse().unwrap();
            assert_eq!(
                build_request(&Method::GET, &uri, KEY).map(|_| ()),
                Err(CliProxyError::RequestRefused),
                "{path}"
            );
        }
        assert_eq!(
            build_request(&Method::GET, &ok, "bad\nkey").map(|_| ()),
            Err(CliProxyError::InvalidManagementKey)
        );
    }

    #[test]
    fn endpoint_accepts_https_and_loopback_http_and_keeps_a_path_prefix() {
        for (base, want) in [
            (
                "https://proxy.example.com",
                "https://proxy.example.com/v0/management/auth-files",
            ),
            (
                "https://proxy.example.com:8443/",
                "https://proxy.example.com:8443/v0/management/auth-files",
            ),
            (
                "https://proxy.example.com/gw/",
                "https://proxy.example.com/gw/v0/management/auth-files",
            ),
            (
                "http://127.0.0.1:8317",
                "http://127.0.0.1:8317/v0/management/auth-files",
            ),
            (
                "http://[::1]:8317",
                "http://[::1]:8317/v0/management/auth-files",
            ),
        ] {
            let endpoint = CliProxyEndpoint::parse(base).unwrap_or_else(|_| panic!("{base}"));
            assert_eq!(endpoint.uri().to_string(), want);
        }
    }

    #[test]
    fn a_base_that_ends_in_v1_keeps_it_in_the_management_url_and_the_identity() {
        let endpoint = CliProxyEndpoint::parse("https://proxy.example.com/v1").unwrap();
        assert_eq!(
            endpoint.uri().to_string(),
            "https://proxy.example.com/v1/v0/management/auth-files"
        );
        assert_eq!(endpoint.origin(), "https://proxy.example.com:443/v1");
    }

    #[test]
    fn endpoint_rejects_unsafe_urls_without_echoing_them() {
        for base in [
            "https://user:hunter2@proxy.example.com",
            "https://hunter2@proxy.example.com",
            "https://proxy.example.com?token=hunter2",
            "https://proxy.example.com/#hunter2",
            "http://proxy.example.com",
            "http://localhost:8317",
            "ftp://proxy.example.com/hunter2",
            "proxy.example.com/hunter2",
            "",
            "https://",
            "https://proxy.example.com:0",
            "https://proxy .example.com/hunter2",
        ] {
            let err = CliProxyEndpoint::parse(base).expect_err(base);
            assert_eq!(err, CliProxyError::InvalidBaseUrl, "{base}");
            let shown = format!("{err} {err:?}");
            assert!(
                !shown.contains("hunter2") && !shown.contains("example.com"),
                "{shown}"
            );
            let via_client =
                CliProxyClient::new(base, Zeroizing::new(KEY.into()), fast()).expect_err(base);
            assert_eq!(via_client, CliProxyError::InvalidBaseUrl);
        }
        let long = format!(
            "https://proxy.example.com/{}",
            "a".repeat(MAX_BASE_URL_BYTES)
        );
        assert_eq!(
            CliProxyEndpoint::parse(&long),
            Err(CliProxyError::InvalidBaseUrl)
        );
    }

    #[tokio::test]
    async fn fetch_sends_exactly_one_get_of_auth_files_and_nothing_else() {
        let stub = stub(Reply::Body(SAMPLE.to_owned())).await;
        let snapshot = client(&stub.base, fast())
            .fetch_auth_files(STARTED_MS)
            .await
            .expect("fetch");
        assert_eq!(snapshot.files.len(), 2);
        assert_eq!(snapshot.request_started_at_ms(), STARTED_MS);
        assert_eq!(snapshot.origin(), stub.base);

        let seen = stub.seen.lock();
        assert_eq!(seen.len(), 1, "exactly one request: {seen:?}");
        assert_eq!(seen[0].method, "GET");
        assert_eq!(seen[0].target, MANAGEMENT_AUTH_FILES_PATH);
        assert_eq!(seen[0].user_agent.as_deref(), Some(CLIENT_USER_AGENT));
        assert_eq!(
            seen[0].authorization.as_deref(),
            Some(format!("Bearer {KEY}").as_str())
        );
        assert!(
            seen.iter()
                .all(|r| r.method != "POST" && !r.target.contains("api-call"))
        );
    }

    #[tokio::test]
    async fn non_2xx_is_a_typed_error_without_body_text() {
        let stub = stub(Reply::Status(500, "SECRET-BODY-TEXT")).await;
        let err = client(&stub.base, fast())
            .fetch_auth_files(STARTED_MS)
            .await
            .expect_err("500");
        assert_eq!(err, CliProxyError::Status(500));
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains("SECRET-BODY-TEXT"), "{shown}");
        assert_eq!(stub.seen.lock().len(), 1, "a failure is not retried");
    }

    #[tokio::test]
    async fn a_redirect_is_an_error_and_is_not_followed() {
        const FOLLOWED: &str = "/followed-redirect";
        let stub = stub(Reply::Redirect(FOLLOWED)).await;
        let err = client(&stub.base, fast())
            .fetch_auth_files(STARTED_MS)
            .await
            .expect_err("302");
        assert_eq!(err, CliProxyError::Status(302));
        let seen = stub.seen.lock();
        assert!(
            seen.iter().all(|r| r.target != FOLLOWED),
            "the Location was followed: {seen:?}"
        );
        assert_eq!(seen.len(), 1);
    }

    #[tokio::test]
    async fn an_oversized_streamed_body_is_cut_off_while_streaming() {
        let limits = CliProxyLimits {
            max_body_bytes: 1024,
            ..fast()
        };
        let total = 64 * 1024 * 1024;
        let stub = stub(Reply::Stream { total }).await;
        let err = client(&stub.base, limits)
            .fetch_auth_files(STARTED_MS)
            .await
            .expect_err("too large");
        assert_eq!(err, CliProxyError::BodyTooLarge { limit: 1024 });
        assert!(
            stub.streamed.load(Ordering::SeqCst) < total,
            "the client hung up instead of buffering the whole body"
        );
    }

    #[tokio::test]
    async fn an_oversized_declared_length_is_refused_before_reading() {
        let limits = CliProxyLimits {
            max_body_bytes: 1024,
            ..fast()
        };
        let stub = stub(Reply::DeclaredLength(10_000_000)).await;
        let err = client(&stub.base, limits)
            .fetch_auth_files(STARTED_MS)
            .await
            .expect_err("declared");
        assert_eq!(err, CliProxyError::BodyTooLarge { limit: 1024 });
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let limits = CliProxyLimits {
            total_timeout: Duration::from_millis(150),
            ..fast()
        };
        let stub = stub(Reply::Hang).await;
        let client = client(&stub.base, limits);
        let err = tokio::time::timeout(Duration::from_secs(5), client.fetch_auth_files(STARTED_MS))
            .await
            .expect("the client's own timeout fires first")
            .expect_err("timeout");
        assert_eq!(err, CliProxyError::Timeout);
    }

    #[tokio::test]
    async fn a_closed_port_is_a_transport_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let err = client(&base, fast())
            .fetch_auth_files(STARTED_MS)
            .await
            .expect_err("refused");
        assert_eq!(err, CliProxyError::Transport);
        assert!(!format!("{err} {err:?}").contains("127.0.0.1"));
    }

    #[tokio::test]
    async fn an_invalid_document_is_a_typed_error_without_body_text() {
        let stub = stub(Reply::Body(
            r#"{"files":[{"auth_index":"SECRET-BODY-TEXT"}]}"#.into(),
        ))
        .await;
        let err = client(&stub.base, fast())
            .fetch_auth_files(STARTED_MS)
            .await
            .expect_err("invalid");
        assert_eq!(err, CliProxyError::InvalidResponse);
        assert!(!format!("{err} {err:?}").contains("SECRET-BODY-TEXT"));
    }

    #[tokio::test]
    async fn the_management_key_never_appears_in_debug_or_errors() {
        let stub = stub(Reply::Status(401, "nope")).await;
        let client = client(&stub.base, fast());
        let mut shown = format!("{client:?}");
        let err = client.fetch_auth_files(STARTED_MS).await.expect_err("401");
        shown.push_str(&format!("{err} {err:?}"));
        for err in [
            CliProxyError::InvalidManagementKey,
            CliProxyError::RequestRefused,
            CliProxyError::Transport,
            CliProxyError::Timeout,
        ] {
            shown.push_str(&format!("{err} {err:?}"));
        }
        let bad_key =
            CliProxyClient::new(&stub.base, Zeroizing::new("bad\nkey-secret".into()), fast());
        let fetched = match bad_key {
            Ok(client) => client.fetch_auth_files(STARTED_MS).await.map(|_| ()),
            Err(err) => Err(err),
        };
        shown.push_str(&format!("{fetched:?}"));
        assert!(
            !shown.contains(KEY) && !shown.contains("key-secret"),
            "{shown}"
        );
        assert!(shown.contains("<redacted>"));
    }

    fn vault_reader(
        vault: &Arc<akort_daemon_kernel::mesh::memory_vault::MemoryVault>,
    ) -> VaultProxyReader {
        VaultProxyReader::new(vault.clone(), fast())
    }

    #[tokio::test]
    async fn the_vault_reader_uses_the_key_its_secret_ref_names() {
        let stub = stub(Reply::Body(SAMPLE.to_owned())).await;
        let vault = Arc::new(akort_daemon_kernel::mesh::memory_vault::MemoryVault::new());
        vault
            .put("akort/account/claude/a1/api-key", KEY.as_bytes())
            .await
            .unwrap();
        let reader = vault_reader(&vault);
        let files = reader
            .auth_files(&stub.base, "keychain:akort/account/claude/a1/api-key")
            .await
            .expect("read");
        assert_eq!(files.len(), 2);
        let seen = stub.seen.lock().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].target, MANAGEMENT_AUTH_FILES_PATH);
        assert_eq!(
            seen[0].authorization.as_deref(),
            Some(format!("Bearer {KEY}").as_str())
        );
        for missing in [
            "vault:akort/account/claude/a2/api-key",
            "akort/account/claude/a1/api-key",
            "keychain:",
        ] {
            assert_eq!(
                reader.auth_files(&stub.base, missing).await,
                Err(CliProxyError::ManagementKeyUnavailable),
                "{missing}"
            );
        }
        assert_eq!(stub.seen.lock().len(), 1, "no request without a key");
    }
}
