//! Push wakeup broker: registrations (TOFU sender pin) and the APNs/FCM delivery seam.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actix_web::{HttpResponse, web};
use async_trait::async_trait;
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, RSA_PKCS1_SHA256, RsaKeyPair,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::clock::{Clock, SystemClock};
use crate::config::{ApnsConfig, ApnsPushType, Config, FcmConfig, PushSinkKind};
use crate::crypto::{self, PushOp};
use crate::error::ApiError;
use crate::state::AppState;
use crate::wire::{
    Platform, PrivacyMode, PushRegistrationRequest, PushRegistrationResponse, WakeKind,
};

pub const REGISTRATION_SKEW_MS: u64 = 300_000;
pub const MAX_REGISTRATIONS_PER_ENV: usize = 32;
/// Live registrations plus their retired tombstones: each registration reserves the slot its tombstone later fills.
pub const MAX_SLOTS_PER_ENV: usize = 64;
pub const MAX_ENVIRONMENTS: usize = 10_000;
pub const MAX_MEMORY_DELIVERIES: usize = 1024;
/// Global bound on live registrations plus retired tombstones.
pub const MAX_REGISTRATIONS_TOTAL: usize = 20_000;
pub const MAX_PUSH_TOKEN_BYTES: usize = 512;
/// A tombstone lives at least this long after receipt.
pub const TOMBSTONE_MIN_TTL_MS: u64 = 600_000;
/// Slack past the last instant a request issued at the tombstone's `issued_at_ms` can pass the skew check.
pub const TOMBSTONE_SKEW_MARGIN_MS: u64 = 1_000;
/// Tombstones for tokens that had no live registration; a separate pool so they can never starve slot-backed deletes.
pub const MAX_UNSEEN_TOMBSTONES_PER_ENV: usize = 16;
pub const MAX_UNSEEN_TOMBSTONES_TOTAL: usize = 4_096;
const GLOBAL_SWEEP_INTERVAL_MS: u64 = 60_000;
/// An environment with no registrations keeps its sender pin this long after its last mutation.
pub const PIN_IDLE_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PushTarget {
    pub platform: Platform,
    pub push_token: String,
}

/// The only thing APNs/FCM ever see; serializes to exactly these 3 keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeupPayload {
    pub environment_id: String,
    pub wake_kind: WakeKind,
    pub opaque_nonce: String,
}

/// Fixed codes only: provider error text can embed push tokens and must never be carried or logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    Unavailable,
    Rejected,
    /// The provider says the token will never work again; the caller prunes it.
    InvalidToken,
}

impl PushError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "sink_unavailable",
            Self::Rejected => "sink_rejected",
            Self::InvalidToken => "invalid_token",
        }
    }
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for PushError {}

#[async_trait]
pub trait PushSink: Send + Sync {
    async fn deliver(&self, target: &PushTarget, payload: &WakeupPayload) -> Result<(), PushError>;
    fn ready(&self) -> bool;
}

/// Deterministic sink for tests and the default config: records the most recent deliveries in order.
#[derive(Debug, Default)]
pub struct MemorySink {
    deliveries: Mutex<VecDeque<(PushTarget, WakeupPayload)>>,
}

impl MemorySink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn deliveries(&self) -> Vec<(PushTarget, WakeupPayload)> {
        self.deliveries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

#[async_trait]
impl PushSink for MemorySink {
    async fn deliver(&self, target: &PushTarget, payload: &WakeupPayload) -> Result<(), PushError> {
        let mut deliveries = self.deliveries.lock().unwrap_or_else(|e| e.into_inner());
        if deliveries.len() >= MAX_MEMORY_DELIVERIES {
            deliveries.pop_front();
        }
        deliveries.push_back((target.clone(), payload.clone()));
        Ok(())
    }

    fn ready(&self) -> bool {
        true
    }
}

/// Per-request bound for provider calls: a stalled provider must not hold a wakeup open.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
const PROVIDER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Backoff before each transient retry; its length is the retry budget.
const RETRY_BACKOFF_MS: [u64; 2] = [20, 50];
/// Provider error bodies are tiny; anything larger is not worth reading.
const MAX_PROVIDER_BODY_BYTES: usize = 16 * 1024;
/// APNs refuses provider tokens older than an hour and throttles refreshes under 20 minutes.
pub const APNS_JWT_TTL_SECS: u64 = 3_000;
pub const FCM_TOKEN_MAX_TTL_SECS: u64 = 3_600;
pub const FCM_TOKEN_REFRESH_MARGIN_SECS: u64 = 60;
pub const FCM_SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
const APNS_INVALID_TOKEN_REASONS: [&str; 3] =
    ["BadDeviceToken", "Unregistered", "DeviceTokenNotForTopic"];

/// Construction failures; fixed codes so key material never reaches a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushConfigError {
    InvalidPrivateKey,
    InvalidBaseUrl,
    HttpClient,
}

impl PushConfigError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidPrivateKey => "invalid_private_key",
            Self::InvalidBaseUrl => "invalid_base_url",
            Self::HttpClient => "http_client",
        }
    }
}

impl fmt::Display for PushConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for PushConfigError {}

fn provider_client() -> Result<reqwest::Client, PushConfigError> {
    reqwest::Client::builder()
        .timeout(PROVIDER_TIMEOUT)
        .connect_timeout(PROVIDER_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| PushConfigError::HttpClient)
}

fn pkcs8_der(private_key_pem: &str) -> Result<Vec<u8>, PushConfigError> {
    pem::parse(private_key_pem.trim())
        .ok()
        .filter(|block| block.tag() == "PRIVATE KEY")
        .map(pem::Pem::into_contents)
        .ok_or(PushConfigError::InvalidPrivateKey)
}

/// Compact JWS: `b64url(header).b64url(claims).b64url(signature)`.
fn signed_jwt(
    header: &serde_json::Value,
    claims: &serde_json::Value,
    sign: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
) -> Option<String> {
    let input = format!(
        "{}.{}",
        crypto::b64_encode(header.to_string().as_bytes()),
        crypto::b64_encode(claims.to_string().as_bytes())
    );
    let signature = sign(input.as_bytes())?;
    Some(format!("{input}.{}", crypto::b64_encode(&signature)))
}

/// A token is spliced into the APNs URL path, so anything that could change the request target is refused.
pub fn is_valid_push_token(token: &str) -> bool {
    !token.is_empty()
        && token != "."
        && token != ".."
        && token.len() <= MAX_PUSH_TOKEN_BYTES
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'\\' | b'%' | b'?' | b'#'))
}

/// A provider credential (APNs JWT or FCM access token) and the second it stops being usable.
struct CachedCredential {
    value: String,
    expires_at_secs: u64,
}

fn cached_credential(
    slot: &mut Option<CachedCredential>,
    stale: Option<&str>,
    now_secs: u64,
    margin_secs: u64,
) -> Option<String> {
    if stale.is_some() && slot.as_ref().map(|c| c.value.as_str()) == stale {
        *slot = None;
    }
    slot.as_ref()
        .filter(|c| now_secs.saturating_add(margin_secs) < c.expires_at_secs)
        .map(|c| c.value.clone())
}

/// One provider round trip, classified before any body text is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Delivered,
    InvalidToken,
    /// The provider refused our credential: refresh it and retry once.
    AuthRejected,
    Transient,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Done(Result<(), PushError>),
    /// Retry after `backoff`; `refresh` discards the credential the failed attempt used.
    Retry {
        refresh: bool,
        backoff: Option<Duration>,
    },
}

/// Shared retry policy: one credential refresh on `AuthRejected`, bounded backoff on `Transient`.
#[derive(Debug, Default)]
struct RetryPolicy {
    reauthed: bool,
    transient_retries: usize,
}

impl RetryPolicy {
    fn next(&mut self, attempt: Attempt) -> Step {
        match attempt {
            Attempt::Delivered => Step::Done(Ok(())),
            Attempt::InvalidToken => Step::Done(Err(PushError::InvalidToken)),
            Attempt::Rejected => Step::Done(Err(PushError::Rejected)),
            Attempt::AuthRejected if !self.reauthed => {
                self.reauthed = true;
                Step::Retry {
                    refresh: true,
                    backoff: None,
                }
            }
            Attempt::AuthRejected => Step::Done(Err(PushError::Rejected)),
            Attempt::Transient => match RETRY_BACKOFF_MS.get(self.transient_retries) {
                Some(ms) => {
                    self.transient_retries += 1;
                    Step::Retry {
                        refresh: false,
                        backoff: Some(Duration::from_millis(*ms)),
                    }
                }
                None => Step::Done(Err(PushError::Unavailable)),
            },
        }
    }
}

async fn read_capped(mut resp: reqwest::Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_PROVIDER_BODY_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

fn is_transient(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// The aps dictionary plus the three opaque wake fields; nothing else ever reaches Apple.
pub fn apns_payload(push_type: ApnsPushType, payload: &WakeupPayload) -> serde_json::Value {
    let aps = match push_type {
        ApnsPushType::Background => json!({"content-available": 1}),
        ApnsPushType::Alert => json!({
            "alert": {"loc-key": format!("AKORT_WAKE_{}", payload.wake_kind.as_str().to_ascii_uppercase())},
            "content-available": 1,
            "sound": "default",
        }),
    };
    json!({"aps": aps, "akort": payload})
}

/// Data-only message: the three opaque wake fields and nothing the OS would render.
pub fn fcm_message(push_token: &str, payload: &WakeupPayload) -> serde_json::Value {
    json!({"message": {
        "token": push_token,
        "data": payload,
        "android": {"priority": "HIGH"},
    }})
}

struct ApnsInner {
    key: EcdsaKeyPair,
    rng: SystemRandom,
    key_id: String,
    team_id: String,
    topic: String,
    base_url: reqwest::Url,
    push_type: ApnsPushType,
    client: reqwest::Client,
    clock: Arc<dyn Clock>,
    jwt: Mutex<Option<CachedCredential>>,
}

impl ApnsInner {
    fn jwt(&self, stale: Option<&str>) -> Option<String> {
        let now_secs = self.clock.now_ms() / 1000;
        let mut slot = self.jwt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(jwt) = cached_credential(&mut slot, stale, now_secs, 0) {
            return Some(jwt);
        }
        let jwt = signed_jwt(
            &json!({"alg": "ES256", "kid": self.key_id}),
            &json!({"iss": self.team_id, "iat": now_secs}),
            |input| Some(self.key.sign(&self.rng, input).ok()?.as_ref().to_vec()),
        )?;
        *slot = Some(CachedCredential {
            value: jwt.clone(),
            expires_at_secs: now_secs.saturating_add(APNS_JWT_TTL_SECS),
        });
        Some(jwt)
    }

    async fn send(&self, url: &str, jwt: &str, body: &[u8]) -> Attempt {
        let priority = match self.push_type {
            ApnsPushType::Alert => "10",
            ApnsPushType::Background => "5",
        };
        let sent = self
            .client
            .post(url)
            .header("authorization", format!("bearer {jwt}"))
            .header("apns-topic", &self.topic)
            .header("apns-push-type", self.push_type.as_str())
            .header("apns-priority", priority)
            .header("content-type", "application/json")
            .body(body.to_vec())
            .send()
            .await;
        let Ok(resp) = sent else {
            return Attempt::Transient;
        };
        let status = resp.status();
        match status.as_u16() {
            _ if status.is_success() => Attempt::Delivered,
            410 => Attempt::InvalidToken,
            400 => {
                #[derive(Deserialize)]
                struct Reason {
                    reason: String,
                }
                let reason = read_capped(resp)
                    .await
                    .and_then(|body| serde_json::from_slice::<Reason>(&body).ok());
                match reason {
                    Some(r) if APNS_INVALID_TOKEN_REASONS.contains(&r.reason.as_str()) => {
                        Attempt::InvalidToken
                    }
                    _ => Attempt::Rejected,
                }
            }
            403 => Attempt::AuthRejected,
            _ if is_transient(status) => Attempt::Transient,
            _ => Attempt::Rejected,
        }
    }

    async fn deliver(&self, target: &PushTarget, payload: &WakeupPayload) -> Result<(), PushError> {
        if target.platform != Platform::Apns {
            return Err(PushError::Rejected);
        }
        if !is_valid_push_token(&target.push_token) {
            return Err(PushError::InvalidToken);
        }
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .map_err(|_| PushError::Rejected)?
            .pop_if_empty()
            .extend(["3", "device", target.push_token.as_str()]);
        let url = url.as_str();
        let body = apns_payload(self.push_type, payload)
            .to_string()
            .into_bytes();
        let mut policy = RetryPolicy::default();
        let mut stale: Option<String> = None;
        loop {
            let (attempt, jwt) = match self.jwt(stale.take().as_deref()) {
                Some(jwt) => (self.send(url, &jwt, &body).await, Some(jwt)),
                None => (Attempt::Transient, None),
            };
            match policy.next(attempt) {
                Step::Done(result) => return result,
                Step::Retry { refresh, backoff } => {
                    stale = jwt.filter(|_| refresh);
                    if let Some(delay) = backoff {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }
}

/// APNs over HTTP/2 with an ES256 provider token; unconfigured it is never ready and fails closed.
#[derive(Clone, Default)]
pub struct ApnsSink {
    inner: Option<Arc<ApnsInner>>,
}

/// Keeps `Arc::new(ApnsSink)` meaning "unconfigured", as it did when the sink was a unit stub.
#[allow(non_upper_case_globals)]
pub const ApnsSink: ApnsSink = ApnsSink::unconfigured();

impl fmt::Debug for ApnsSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApnsSink")
            .field("configured", &self.inner.is_some())
            .finish()
    }
}

impl ApnsSink {
    pub const fn unconfigured() -> Self {
        Self { inner: None }
    }

    pub fn new(config: ApnsConfig) -> Result<Self, PushConfigError> {
        Self::with_clock(config, Arc::new(SystemClock))
    }

    pub fn with_clock(config: ApnsConfig, clock: Arc<dyn Clock>) -> Result<Self, PushConfigError> {
        let rng = SystemRandom::new();
        let der = pkcs8_der(&config.private_key_pem)?;
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
            .map_err(|_| PushConfigError::InvalidPrivateKey)?;
        let base_url = reqwest::Url::parse(&config.base_url)
            .ok()
            .filter(|url| !url.cannot_be_a_base())
            .ok_or(PushConfigError::InvalidBaseUrl)?;
        Ok(Self {
            inner: Some(Arc::new(ApnsInner {
                key,
                rng,
                key_id: config.key_id,
                team_id: config.team_id,
                topic: config.topic,
                base_url,
                push_type: config.push_type,
                client: provider_client()?,
                clock,
                jwt: Mutex::new(None),
            })),
        })
    }
}

#[async_trait]
impl PushSink for ApnsSink {
    async fn deliver(&self, target: &PushTarget, payload: &WakeupPayload) -> Result<(), PushError> {
        match &self.inner {
            Some(inner) => inner.deliver(target, payload).await,
            None => Err(PushError::Unavailable),
        }
    }

    fn ready(&self) -> bool {
        self.inner.is_some()
    }
}

struct FcmInner {
    key: RsaKeyPair,
    rng: SystemRandom,
    client_email: String,
    token_url: String,
    send_url: String,
    client: reqwest::Client,
    clock: Arc<dyn Clock>,
    /// Async lock: concurrent deliveries share one token exchange instead of racing.
    token: tokio::sync::Mutex<Option<CachedCredential>>,
}

impl FcmInner {
    fn assertion(&self, now_secs: u64) -> Option<String> {
        signed_jwt(
            &json!({"alg": "RS256", "typ": "JWT"}),
            &json!({
                "iss": self.client_email,
                "scope": FCM_SCOPE,
                "aud": self.token_url,
                "iat": now_secs,
                "exp": now_secs + FCM_TOKEN_MAX_TTL_SECS,
            }),
            |input| {
                let mut signature = vec![0; self.key.public().modulus_len()];
                self.key
                    .sign(&RSA_PKCS1_SHA256, &self.rng, input, &mut signature)
                    .ok()?;
                Some(signature)
            },
        )
    }

    async fn access_token(&self, stale: Option<&str>) -> Result<String, Attempt> {
        let mut slot = self.token.lock().await;
        let now_secs = self.clock.now_ms() / 1000;
        if let Some(token) =
            cached_credential(&mut slot, stale, now_secs, FCM_TOKEN_REFRESH_MARGIN_SECS)
        {
            return Ok(token);
        }
        let assertion = self.assertion(now_secs).ok_or(Attempt::Transient)?;
        let resp = self
            .client
            .post(&self.token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!(
                "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}"
            ))
            .send()
            .await
            .map_err(|_| Attempt::Transient)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(if is_transient(status) {
                Attempt::Transient
            } else {
                Attempt::Rejected
            });
        }
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: String,
            expires_in: Option<u64>,
        }
        let grant = read_capped(resp)
            .await
            .and_then(|body| serde_json::from_slice::<TokenResponse>(&body).ok())
            .filter(|grant| !grant.access_token.is_empty())
            .ok_or(Attempt::Rejected)?;
        let ttl = grant
            .expires_in
            .unwrap_or(FCM_TOKEN_MAX_TTL_SECS)
            .min(FCM_TOKEN_MAX_TTL_SECS);
        *slot = Some(CachedCredential {
            value: grant.access_token.clone(),
            expires_at_secs: now_secs.saturating_add(ttl),
        });
        Ok(grant.access_token)
    }

    async fn send(&self, access_token: &str, body: &[u8]) -> Attempt {
        let sent = self
            .client
            .post(&self.send_url)
            .header("authorization", format!("Bearer {access_token}"))
            .header("content-type", "application/json")
            .body(body.to_vec())
            .send()
            .await;
        let Ok(resp) = sent else {
            return Attempt::Transient;
        };
        let status = resp.status();
        match status.as_u16() {
            _ if status.is_success() => Attempt::Delivered,
            410 => Attempt::InvalidToken,
            400 | 404 => {
                let unregistered = read_capped(resp)
                    .await
                    .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                    .is_some_and(|body| fcm_error_is_unregistered(&body));
                if unregistered {
                    Attempt::InvalidToken
                } else {
                    Attempt::Rejected
                }
            }
            401 => Attempt::AuthRejected,
            _ if is_transient(status) => Attempt::Transient,
            _ => Attempt::Rejected,
        }
    }

    async fn deliver(&self, target: &PushTarget, payload: &WakeupPayload) -> Result<(), PushError> {
        if target.platform != Platform::Fcm {
            return Err(PushError::Rejected);
        }
        if !is_valid_push_token(&target.push_token) {
            return Err(PushError::InvalidToken);
        }
        let body = fcm_message(&target.push_token, payload)
            .to_string()
            .into_bytes();
        let mut policy = RetryPolicy::default();
        let mut stale: Option<String> = None;
        loop {
            let (attempt, token) = match self.access_token(stale.take().as_deref()).await {
                Ok(token) => (self.send(&token, &body).await, Some(token)),
                Err(attempt) => (attempt, None),
            };
            match policy.next(attempt) {
                Step::Done(result) => return result,
                Step::Retry { refresh, backoff } => {
                    stale = token.filter(|_| refresh);
                    if let Some(delay) = backoff {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }
}

/// `error.details[].errorCode == "UNREGISTERED"` in a google.rpc.Status body.
fn fcm_error_is_unregistered(body: &serde_json::Value) -> bool {
    body["error"]["details"]
        .as_array()
        .is_some_and(|details| details.iter().any(|d| d["errorCode"] == "UNREGISTERED"))
}

/// FCM HTTP v1 with a cached OAuth2 service-account token; unconfigured it is never ready and fails closed.
#[derive(Clone, Default)]
pub struct FcmSink {
    inner: Option<Arc<FcmInner>>,
}

/// Keeps `Arc::new(FcmSink)` meaning "unconfigured", as it did when the sink was a unit stub.
#[allow(non_upper_case_globals)]
pub const FcmSink: FcmSink = FcmSink::unconfigured();

impl fmt::Debug for FcmSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FcmSink")
            .field("configured", &self.inner.is_some())
            .finish()
    }
}

impl FcmSink {
    pub const fn unconfigured() -> Self {
        Self { inner: None }
    }

    pub fn new(config: FcmConfig) -> Result<Self, PushConfigError> {
        Self::with_clock(config, Arc::new(SystemClock))
    }

    pub fn with_clock(config: FcmConfig, clock: Arc<dyn Clock>) -> Result<Self, PushConfigError> {
        let der = pkcs8_der(&config.private_key_pem)?;
        let key = RsaKeyPair::from_pkcs8(&der).map_err(|_| PushConfigError::InvalidPrivateKey)?;
        Ok(Self {
            inner: Some(Arc::new(FcmInner {
                key,
                rng: SystemRandom::new(),
                client_email: config.client_email,
                send_url: format!(
                    "{}/v1/projects/{}/messages:send",
                    config.base_url, config.project_id
                ),
                token_url: config.token_url,
                client: provider_client()?,
                clock,
                token: tokio::sync::Mutex::new(None),
            })),
        })
    }
}

#[async_trait]
impl PushSink for FcmSink {
    async fn deliver(&self, target: &PushTarget, payload: &WakeupPayload) -> Result<(), PushError> {
        match &self.inner {
            Some(inner) => inner.deliver(target, payload).await,
            None => Err(PushError::Unavailable),
        }
    }

    fn ready(&self) -> bool {
        self.inner.is_some()
    }
}

/// Unconfigured provider sinks: kept for callers that only know the kind.
pub fn sink_for(kind: PushSinkKind) -> Arc<dyn PushSink> {
    match kind {
        PushSinkKind::Memory => Arc::new(MemorySink::new()),
        PushSinkKind::Apns => Arc::new(ApnsSink::unconfigured()),
        PushSinkKind::Fcm => Arc::new(FcmSink::unconfigured()),
    }
}

/// Missing or unusable credentials fail closed: the sink stays unready and `/readyz` reports it.
fn configured_or_log<S: Default>(
    provider: &'static str,
    built: Option<Result<S, PushConfigError>>,
) -> S {
    match built {
        Some(Ok(sink)) => sink,
        Some(Err(err)) => {
            tracing::error!(
                provider,
                error_code = err.code(),
                "push sink credentials rejected; not ready"
            );
            S::default()
        }
        None => {
            tracing::error!(
                provider,
                "push sink selected without credentials; not ready"
            );
            S::default()
        }
    }
}

pub fn sink_for_config(config: &Config) -> Arc<dyn PushSink> {
    match config.push_sink {
        PushSinkKind::Memory => Arc::new(MemorySink::new()),
        PushSinkKind::Apns => Arc::new(configured_or_log(
            "apns",
            config.apns.clone().map(ApnsSink::new),
        )),
        PushSinkKind::Fcm => Arc::new(configured_or_log(
            "fcm",
            config.fcm.clone().map(FcmSink::new),
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushEnvSummary {
    pub privacy_mode: PrivacyMode,
    pub registrations: usize,
}

/// Everything `wakeup.rs` needs to verify and fan out one wakeup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeRoute {
    pub sender_pub_b64: String,
    pub privacy_mode: PrivacyMode,
    pub targets: Vec<PushTarget>,
}

/// One pinned environment: the sender pin outlives its registrations.
#[derive(Debug)]
struct EnvRegistrations {
    sender_pub_b64: String,
    last_mutation_at_ms: u64,
    by_token: HashMap<String, Registration>,
    /// Deleted registrations; each fills the slot its registration reserved.
    retired: HashMap<TokenKey, Tombstone>,
    /// Deletes of tokens with no live registration, bounded by their own pool.
    unseen: HashMap<TokenKey, Tombstone>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Counts {
    /// Sum of `by_token.len()` over all envs.
    registrations: usize,
    /// Sum of `retired.len()`.
    retired: usize,
    /// Sum of `unseen.len()`.
    unseen: usize,
}

impl Counts {
    fn slots(&self) -> usize {
        self.registrations + self.retired
    }

    fn swept(&mut self, swept: Swept) {
        self.retired -= swept.retired;
        self.unseen -= swept.unseen;
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Swept {
    retired: usize,
    unseen: usize,
}

/// SHA-256 of the push token: tombstones keep a fixed 32 bytes instead of the token.
type TokenKey = [u8; 32];

fn token_key(token: &str) -> TokenKey {
    Sha256::digest(token.as_bytes()).into()
}

#[derive(Debug, Clone)]
struct Registration {
    platform: Platform,
    privacy_mode: PrivacyMode,
    issued_at_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct Tombstone {
    issued_at_ms: u64,
    expires_at_ms: u64,
}

impl EnvRegistrations {
    fn new(sender_pub_b64: &str, now_ms: u64) -> Self {
        Self {
            sender_pub_b64: sender_pub_b64.to_owned(),
            last_mutation_at_ms: now_ms,
            by_token: HashMap::new(),
            retired: HashMap::new(),
            unseen: HashMap::new(),
        }
    }

    fn slots(&self) -> usize {
        self.by_token.len() + self.retired.len()
    }

    /// Generic if any registration asked for generic: the most private choice wins.
    fn privacy_mode(&self) -> PrivacyMode {
        if self
            .by_token
            .values()
            .any(|r| r.privacy_mode == PrivacyMode::Generic)
        {
            PrivacyMode::Generic
        } else {
            PrivacyMode::Typed
        }
    }

    fn pin_expired(&self, now_ms: u64) -> bool {
        self.by_token.is_empty()
            && now_ms.saturating_sub(self.last_mutation_at_ms) >= PIN_IDLE_TTL_MS
    }

    /// Sender pin and per-token monotonic order; run after `sweep_tombstones`.
    fn admit(&self, req: &PushRegistrationRequest, key: &TokenKey) -> Result<(), ApiError> {
        if self.sender_pub_b64 != req.sender_pub_b64 {
            return Err(ApiError::Conflict("sender_mismatch"));
        }
        let last_seen = self
            .by_token
            .get(&req.push_token)
            .map(|r| r.issued_at_ms)
            .into_iter()
            .chain(self.retired.get(key).map(|t| t.issued_at_ms))
            .chain(self.unseen.get(key).map(|t| t.issued_at_ms))
            .max();
        if last_seen.is_some_and(|last| req.issued_at_ms <= last) {
            return Err(ApiError::Conflict("stale_mutation"));
        }
        Ok(())
    }

    fn sweep_tombstones(&mut self, now_ms: u64) -> Swept {
        let (retired, unseen) = (self.retired.len(), self.unseen.len());
        self.retired.retain(|_, t| t.expires_at_ms > now_ms);
        self.unseen.retain(|_, t| t.expires_at_ms > now_ms);
        Swept {
            retired: retired - self.retired.len(),
            unseen: unseen - self.unseen.len(),
        }
    }
}

/// Outlives every request that can still pass the skew check, and lasts at least the minimum from receipt.
fn tombstone(issued_at_ms: u64, now_ms: u64) -> Tombstone {
    Tombstone {
        issued_at_ms,
        expires_at_ms: issued_at_ms
            .saturating_add(REGISTRATION_SKEW_MS + TOMBSTONE_SKEW_MARGIN_MS)
            .max(now_ms.saturating_add(TOMBSTONE_MIN_TTL_MS)),
    }
}

#[derive(Debug, Default)]
struct StoreInner {
    envs: HashMap<String, EnvRegistrations>,
    /// Every change to a table goes through these.
    counts: Counts,
    last_global_sweep_ms: u64,
}

impl StoreInner {
    fn drop_env(&mut self, environment_id: &str) {
        if let Some(regs) = self.envs.remove(environment_id) {
            self.counts.registrations -= regs.by_token.len();
            self.counts.retired -= regs.retired.len();
            self.counts.unseen -= regs.unseen.len();
        }
    }

    fn drop_env_if_pin_expired(&mut self, environment_id: &str, now_ms: u64) {
        if self
            .envs
            .get(environment_id)
            .is_some_and(|regs| regs.pin_expired(now_ms))
        {
            self.drop_env(environment_id);
        }
    }

    fn drop_idle_pins(&mut self, now_ms: u64) {
        let idle: Vec<_> = self
            .envs
            .iter()
            .filter(|(_, regs)| regs.pin_expired(now_ms))
            .map(|(id, _)| id.clone())
            .collect();
        for id in idle {
            self.drop_env(&id);
        }
    }

    /// Untouched environments never sweep themselves, so a full table reclaims them here, at most once a minute.
    fn sweep_all_tombstones_if_due(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.last_global_sweep_ms) < GLOBAL_SWEEP_INTERVAL_MS {
            return;
        }
        self.last_global_sweep_ms = now_ms;
        for regs in self.envs.values_mut() {
            self.counts.swept(regs.sweep_tombstones(now_ms));
        }
    }
}

#[derive(Debug, Default)]
pub struct PushStore {
    inner: Mutex<StoreInner>,
}

impl PushStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn responsive(&self) -> bool {
        crate::state::lock_healthy(&self.inner)
    }

    /// Environments that currently hold at least one registration.
    pub fn environment_summaries(&self) -> BTreeMap<String, PushEnvSummary> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .envs
            .iter()
            .filter(|(_, regs)| !regs.by_token.is_empty())
            .map(|(env, regs)| {
                (
                    env.clone(),
                    PushEnvSummary {
                        privacy_mode: regs.privacy_mode(),
                        registrations: regs.by_token.len(),
                    },
                )
            })
            .collect()
    }

    /// Upserts by `(environment_id, push_token)`; the first sender to register an environment pins it.
    pub fn register(
        &self,
        req: &PushRegistrationRequest,
        now_ms: u64,
    ) -> Result<PushEnvSummary, ApiError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.drop_env_if_pin_expired(&req.environment_id, now_ms);
        if guard.counts.slots() >= MAX_REGISTRATIONS_TOTAL {
            guard.sweep_all_tombstones_if_due(now_ms);
        }
        if !guard.envs.contains_key(&req.environment_id) {
            if guard.envs.len() >= MAX_ENVIRONMENTS {
                guard.drop_idle_pins(now_ms);
                if guard.envs.len() >= MAX_ENVIRONMENTS {
                    return Err(ApiError::Capacity);
                }
            }
            if guard.counts.slots() >= MAX_REGISTRATIONS_TOTAL {
                return Err(ApiError::Capacity);
            }
        }
        let StoreInner { envs, counts, .. } = &mut *guard;
        let key = token_key(&req.push_token);
        let regs = envs
            .entry(req.environment_id.clone())
            .or_insert_with(|| EnvRegistrations::new(&req.sender_pub_b64, now_ms));
        counts.swept(regs.sweep_tombstones(now_ms));
        regs.admit(req, &key)?;
        let is_new = !regs.by_token.contains_key(&req.push_token);
        let reuses_slot = regs.retired.contains_key(&key);
        if is_new
            && (regs.by_token.len() >= MAX_REGISTRATIONS_PER_ENV
                || (!reuses_slot
                    && (regs.slots() >= MAX_SLOTS_PER_ENV
                        || counts.slots() >= MAX_REGISTRATIONS_TOTAL)))
        {
            return Err(ApiError::Capacity);
        }
        counts.retired -= usize::from(regs.retired.remove(&key).is_some());
        counts.unseen -= usize::from(regs.unseen.remove(&key).is_some());
        regs.by_token.insert(
            req.push_token.clone(),
            Registration {
                platform: req.platform,
                privacy_mode: req.privacy_mode,
                issued_at_ms: req.issued_at_ms,
            },
        );
        counts.registrations += usize::from(is_new);
        regs.last_mutation_at_ms = now_ms;
        Ok(PushEnvSummary {
            privacy_mode: regs.privacy_mode(),
            registrations: regs.by_token.len(),
        })
    }

    /// Removes one token and leaves a tombstone; the sender pin stays.
    /// A registered token turns into a tombstone in its own slot, so it never fails for capacity;
    /// only a delete of a token with no registration or tombstone draws on the bounded unseen pool.
    pub fn unregister(
        &self,
        req: &PushRegistrationRequest,
        now_ms: u64,
    ) -> Result<PushEnvSummary, ApiError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.drop_env_if_pin_expired(&req.environment_id, now_ms);
        if guard.counts.unseen >= MAX_UNSEEN_TOMBSTONES_TOTAL {
            guard.sweep_all_tombstones_if_due(now_ms);
        }
        let StoreInner { envs, counts, .. } = &mut *guard;
        let key = token_key(&req.push_token);
        let regs = envs
            .get_mut(&req.environment_id)
            .ok_or(ApiError::NotFound)?;
        counts.swept(regs.sweep_tombstones(now_ms));
        regs.admit(req, &key)?;
        let tombstone = tombstone(req.issued_at_ms, now_ms);
        if regs.by_token.remove(&req.push_token).is_some() {
            counts.registrations -= 1;
            counts.retired += 1;
            regs.retired.insert(key, tombstone);
        } else if let Some(existing) = regs.retired.get_mut(&key) {
            *existing = tombstone;
        } else if let Some(existing) = regs.unseen.get_mut(&key) {
            *existing = tombstone;
        } else if regs.unseen.len() >= MAX_UNSEEN_TOMBSTONES_PER_ENV
            || counts.unseen >= MAX_UNSEEN_TOMBSTONES_TOTAL
        {
            return Err(ApiError::Capacity);
        } else {
            counts.unseen += 1;
            regs.unseen.insert(key, tombstone);
        }
        regs.last_mutation_at_ms = now_ms;
        Ok(PushEnvSummary {
            privacy_mode: if regs.by_token.is_empty() {
                req.privacy_mode
            } else {
                regs.privacy_mode()
            },
            registrations: regs.by_token.len(),
        })
    }

    /// Drops a token the provider reported as permanently invalid; the sender pin stays.
    pub fn prune_invalid_token(&self, environment_id: &str, push_token: &str, now_ms: u64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let StoreInner { envs, counts, .. } = &mut *guard;
        let Some(regs) = envs.get_mut(environment_id) else {
            return false;
        };
        if regs.by_token.remove(push_token).is_none() {
            return false;
        }
        counts.registrations -= 1;
        regs.last_mutation_at_ms = now_ms;
        true
    }

    pub fn wake_route(&self, environment_id: &str) -> Option<WakeRoute> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let regs = inner.envs.get(environment_id)?;
        if regs.by_token.is_empty() {
            return None;
        }
        Some(WakeRoute {
            sender_pub_b64: regs.sender_pub_b64.clone(),
            privacy_mode: regs.privacy_mode(),
            targets: regs
                .by_token
                .iter()
                .map(|(token, r)| PushTarget {
                    platform: r.platform,
                    push_token: token.clone(),
                })
                .collect(),
        })
    }
}

/// Format, freshness and an op-bound sender signature; pinning and ordering are checked by the store under its lock.
fn authenticate(
    state: &AppState,
    req: &PushRegistrationRequest,
    op: PushOp,
) -> Result<(), ApiError> {
    req.validate()?;
    if req.push_token.len() > MAX_PUSH_TOKEN_BYTES {
        return Err(ApiError::Validation("invalid_push_token"));
    }
    if state.now_ms().abs_diff(req.issued_at_ms) > REGISTRATION_SKEW_MS {
        return Err(ApiError::StaleTimestamp);
    }
    let message = crypto::push_mutation_message(
        op,
        &req.environment_id,
        req.platform,
        &req.push_token,
        req.privacy_mode,
        req.issued_at_ms,
    );
    crypto::verify_ed25519(&req.sender_pub_b64, message.as_bytes(), &req.sig_b64)?;
    Ok(())
}

fn registration_response(environment_id: &str, summary: PushEnvSummary) -> HttpResponse {
    HttpResponse::Ok().json(PushRegistrationResponse {
        environment_id: environment_id.to_owned(),
        privacy_mode: summary.privacy_mode,
        registrations: summary.registrations,
    })
}

/// `PUT /v1/push/registrations` → 200 `PushRegistrationResponse`.
pub async fn register(
    state: web::Data<AppState>,
    body: web::Json<PushRegistrationRequest>,
) -> Result<HttpResponse, ApiError> {
    authenticate(&state, &body, PushOp::Register)?;
    let summary = state.push.register(&body, state.now_ms())?;
    Ok(registration_response(&body.environment_id, summary))
}

/// `DELETE /v1/push/registrations` → 200 `PushRegistrationResponse` (remaining count).
pub async fn unregister(
    state: web::Data<AppState>,
    body: web::Json<PushRegistrationRequest>,
) -> Result<HttpResponse, ApiError> {
    authenticate(&state, &body, PushOp::Unregister)?;
    let summary = state.push.unregister(&body, state.now_ms())?;
    Ok(registration_response(&body.environment_id, summary))
}

#[cfg(test)]
pub(crate) mod test_support {
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::{Value, json};

    use crate::crypto::{self, PushOp};
    use crate::wire::{Platform, PrivacyMode};

    pub(crate) fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub(crate) fn pub_b64(key: &SigningKey) -> String {
        crypto::b64_encode(key.verifying_key().as_bytes())
    }

    pub(crate) fn sign(key: &SigningKey, message: &str) -> String {
        crypto::b64_encode(&key.sign(message.as_bytes()).to_bytes())
    }

    /// Body for `PUT`/`DELETE /v1/push/registrations` signed for `op` by `key` (which is also the claimed sender).
    pub(crate) fn mutation_json(
        op: PushOp,
        key: &SigningKey,
        environment_id: &str,
        push_token: &str,
        privacy_mode: PrivacyMode,
        issued_at_ms: u64,
    ) -> Value {
        let message = crypto::push_mutation_message(
            op,
            environment_id,
            Platform::Test,
            push_token,
            privacy_mode,
            issued_at_ms,
        );
        json!({
            "environment_id": environment_id,
            "platform": "test",
            "push_token": push_token,
            "privacy_mode": privacy_mode.as_str(),
            "sender_pub_b64": pub_b64(key),
            "issued_at_ms": issued_at_ms,
            "sig_b64": sign(key, &message),
        })
    }

    pub(crate) fn registration_json(
        key: &SigningKey,
        environment_id: &str,
        push_token: &str,
        privacy_mode: PrivacyMode,
        issued_at_ms: u64,
    ) -> Value {
        mutation_json(
            PushOp::Register,
            key,
            environment_id,
            push_token,
            privacy_mode,
            issued_at_ms,
        )
    }

    pub(crate) fn unregistration_json(
        key: &SigningKey,
        environment_id: &str,
        push_token: &str,
        privacy_mode: PrivacyMode,
        issued_at_ms: u64,
    ) -> Value {
        mutation_json(
            PushOp::Unregister,
            key,
            environment_id,
            push_token,
            privacy_mode,
            issued_at_ms,
        )
    }

    /// Calls the app and returns `(status, json body)`.
    macro_rules! send {
        ($app:expr, $req:expr) => {{
            let resp = actix_web::test::call_service(&$app, $req.to_request()).await;
            let status = resp.status();
            let bytes = actix_web::test::read_body(resp).await;
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            )
        }};
    }
    pub(crate) use send;
}

#[cfg(test)]
mod tests {
    use super::test_support::{registration_json, sign, signing_key, unregistration_json};
    use super::*;
    use crate::build_app;
    use crate::testing::{self, TEST_START_MS};
    use actix_web::http::StatusCode;
    use actix_web::test::{self, TestRequest};
    use serde_json::json;

    const ENV: &str = "env_1";
    const T0: u64 = TEST_START_MS;

    fn registration(token: &str, mode: PrivacyMode, issued_at_ms: u64) -> PushRegistrationRequest {
        PushRegistrationRequest {
            environment_id: ENV.into(),
            platform: Platform::Test,
            push_token: token.into(),
            privacy_mode: mode,
            sender_pub_b64: "pin".into(),
            issued_at_ms,
            sig_b64: String::new(),
        }
    }

    #[actix_web::test]
    async fn register_upserts_and_unregister_reverses_to_empty() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);
        let put = |token: &str, mode, at| {
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(&key, ENV, token, mode, at))
        };
        let delete = |token: &str, at| {
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    ENV,
                    token,
                    PrivacyMode::Typed,
                    at,
                ))
        };

        let (status, body) = test_support::send!(app, put("tok_a", PrivacyMode::Typed, T0));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"environment_id": ENV, "privacy_mode": "typed", "registrations": 1})
        );

        let (_, body) = test_support::send!(app, put("tok_a", PrivacyMode::Generic, T0 + 1));
        assert_eq!(body["registrations"], 1);
        assert_eq!(body["privacy_mode"], "generic");

        let (_, body) = test_support::send!(app, put("tok_b", PrivacyMode::Typed, T0));
        assert_eq!(body["registrations"], 2);

        let (status, body) = test_support::send!(app, delete("tok_a", T0 + 2));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["registrations"], 1);
        assert_eq!(body["privacy_mode"], "typed");

        let (_, body) = test_support::send!(app, delete("tok_a", T0 + 3));
        assert_eq!(
            body["registrations"], 1,
            "deleting an absent token is idempotent"
        );

        let (_, body) = test_support::send!(app, delete("tok_b", T0 + 1));
        assert_eq!(body["registrations"], 0);
        assert!(h.state.push.environment_summaries().is_empty());
        assert!(h.state.push.wake_route(ENV).is_none());

        let (status, body) = test_support::send!(app, delete("tok_b", T0 + 2));
        assert_eq!(
            status,
            StatusCode::OK,
            "the pinned env still accepts deletes"
        );
        assert_eq!(body["registrations"], 0);

        let (status, body) = test_support::send!(
            app,
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    "never_seen",
                    "tok",
                    PrivacyMode::Typed,
                    T0
                ))
        );
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");

        let (_, body) = test_support::send!(app, put("tok_c", PrivacyMode::Typed, T0));
        assert_eq!(body["registrations"], 1, "the env can be registered again");
    }

    #[actix_web::test]
    async fn tofu_pins_first_sender_per_environment() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let first = signing_key(1);
        let other = signing_key(2);

        let (status, _) = test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(
                    &first,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    T0
                ))
        );
        assert_eq!(status, StatusCode::OK);

        let put = registration_json(&other, ENV, "tok", PrivacyMode::Typed, T0);
        let delete = unregistration_json(&other, ENV, "tok", PrivacyMode::Typed, T0);
        for request in [
            TestRequest::put().set_json(put),
            TestRequest::delete().set_json(delete),
        ] {
            let (status, body) = test_support::send!(app, request.uri("/v1/push/registrations"));
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"], "sender_mismatch");
        }
        assert_eq!(h.state.push.environment_summaries()[ENV].registrations, 1);

        let other_env = registration_json(&other, "env_2", "tok", PrivacyMode::Typed, T0);
        let (status, _) = test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(other_env)
        );
        assert_eq!(status, StatusCode::OK, "pins are per environment");
    }

    #[actix_web::test]
    async fn pin_survives_the_last_delete_until_idle_ttl() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let first = signing_key(1);
        let other = signing_key(2);
        let put = |key, token: &str, at| {
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(key, ENV, token, PrivacyMode::Typed, at))
        };

        test_support::send!(app, put(&first, "tok", T0));
        let (status, body) = test_support::send!(
            app,
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &first,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    T0 + 1
                ))
        );
        assert_eq!(
            (status, &body["registrations"]),
            (StatusCode::OK, &json!(0))
        );

        let (status, body) = test_support::send!(app, put(&other, "tok2", T0 + 2));
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::CONFLICT, Some("sender_mismatch")),
            "an empty env keeps its pin"
        );

        h.clock.advance(PIN_IDLE_TTL_MS - 1);
        let at = T0 + PIN_IDLE_TTL_MS;
        let (status, _) = test_support::send!(app, put(&other, "tok2", at));
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "pin lives until the full idle TTL"
        );

        h.clock.advance(1);
        let (status, _) = test_support::send!(app, put(&other, "tok2", at + 1));
        assert_eq!(status, StatusCode::OK, "idle pin expired");
        assert_eq!(h.state.push.environment_summaries()[ENV].registrations, 1);
    }

    #[actix_web::test]
    async fn signatures_are_bound_to_the_operation() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);

        test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(&key, ENV, "tok", PrivacyMode::Typed, T0))
        );

        let (status, body) = test_support::send!(
            app,
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(registration_json(
                    &key,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    T0 + 1
                ))
        );
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("bad_signature")),
            "a register signature cannot authorize a delete"
        );
        assert_eq!(h.state.push.environment_summaries()[ENV].registrations, 1);

        let (status, body) = test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    T0 + 1
                ))
        );
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("bad_signature")),
            "an unregister signature cannot authorize a register"
        );
    }

    #[actix_web::test]
    async fn stale_mutations_are_rejected_per_token() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);
        let put = |token: &str, mode, at| {
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(&key, ENV, token, mode, at))
        };
        let stale = |(status, body): (StatusCode, serde_json::Value)| {
            (status, body["error"].as_str().map(str::to_owned))
        };
        let expected = (StatusCode::CONFLICT, Some("stale_mutation".to_owned()));

        let (status, _) = test_support::send!(app, put("tok", PrivacyMode::Generic, T0 + 2));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            stale(test_support::send!(
                app,
                put("tok", PrivacyMode::Typed, T0 + 1)
            )),
            expected,
            "delayed typed@t1 must not overwrite generic@t2"
        );
        assert_eq!(
            stale(test_support::send!(
                app,
                put("tok", PrivacyMode::Typed, T0 + 2)
            )),
            expected,
            "an equal timestamp is a replay"
        );
        assert_eq!(
            h.state.push.environment_summaries()[ENV].privacy_mode,
            PrivacyMode::Generic
        );
        let (status, _) = test_support::send!(app, put("other_tok", PrivacyMode::Typed, T0 + 1));
        assert_eq!(status, StatusCode::OK, "ordering is per token");

        let (status, _) = test_support::send!(
            app,
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    T0 + 3
                ))
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            stale(test_support::send!(
                app,
                put("tok", PrivacyMode::Typed, T0 + 2)
            )),
            expected,
            "a delayed register cannot resurrect a deleted token"
        );
        let (status, _) = test_support::send!(app, put("tok", PrivacyMode::Typed, T0 + 4));
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn tombstones_expire() {
        let store = PushStore::new();
        store
            .register(&registration("keep", PrivacyMode::Typed, 100), 100)
            .unwrap();
        store
            .register(&registration("tok", PrivacyMode::Typed, 100), 100)
            .unwrap();
        store
            .unregister(&registration("tok", PrivacyMode::Typed, 200), 200)
            .unwrap();

        let stale = store.register(&registration("tok", PrivacyMode::Typed, 150), 200);
        assert_eq!(stale.unwrap_err(), ApiError::Conflict("stale_mutation"));
        let stale = store.register(
            &registration("tok", PrivacyMode::Typed, 150),
            200 + TOMBSTONE_MIN_TTL_MS - 1,
        );
        assert_eq!(stale.unwrap_err(), ApiError::Conflict("stale_mutation"));
        store
            .register(
                &registration("tok", PrivacyMode::Typed, 150),
                200 + TOMBSTONE_MIN_TTL_MS,
            )
            .expect("expired tombstone no longer constrains");
    }

    fn unseen_count(store: &PushStore) -> usize {
        store.inner.lock().unwrap().envs[ENV].unseen.len()
    }

    /// The running counters must equal what the tables actually hold.
    fn assert_counters_match(store: &PushStore) -> Counts {
        let inner = store.inner.lock().unwrap();
        let held = Counts {
            registrations: inner.envs.values().map(|r| r.by_token.len()).sum(),
            retired: inner.envs.values().map(|r| r.retired.len()).sum(),
            unseen: inner.envs.values().map(|r| r.unseen.len()).sum(),
        };
        assert_eq!(inner.counts, held);
        held
    }

    fn counts(registrations: usize, retired: usize, unseen: usize) -> Counts {
        Counts {
            registrations,
            retired,
            unseen,
        }
    }

    /// Fills the global unseen pool with `per_env`-sized batches; returns the number of environments used.
    fn fill_unseen_pool(store: &PushStore) -> usize {
        let per_env = MAX_UNSEEN_TOMBSTONES_PER_ENV;
        let envs = MAX_UNSEEN_TOMBSTONES_TOTAL / per_env;
        for env in 0..envs {
            store.register(&env_req(env, "seed", 100), 100).unwrap();
            for i in 0..per_env {
                store
                    .unregister(&env_req(env, &format!("gone{i}"), 200), 200)
                    .unwrap();
            }
        }
        envs
    }

    fn env_req(env: usize, token: &str, at: u64) -> PushRegistrationRequest {
        let mut req = registration(token, PrivacyMode::Typed, at);
        req.environment_id = format!("env{env}");
        req
    }

    #[test]
    fn flooding_unseen_deletes_cannot_block_another_env_deleting_an_active_token() {
        let store = PushStore::new();
        let flood_envs = fill_unseen_pool(&store);
        let victim = flood_envs;
        store.register(&env_req(victim, "keep", 100), 100).unwrap();
        let before = assert_counters_match(&store);
        assert_eq!(before.unseen, MAX_UNSEEN_TOMBSTONES_TOTAL);

        let refused = store.unregister(&env_req(victim, "never-registered", 300), 300);
        assert_eq!(refused.unwrap_err(), ApiError::Capacity);
        assert_eq!(
            assert_counters_match(&store),
            before,
            "refusal changed nothing"
        );

        store
            .unregister(&env_req(victim, "keep", 300), 300)
            .expect("an active token always has its own slot");
        assert!(store.wake_route(&format!("env{victim}")).is_none());
        let after = counts(flood_envs, 1, MAX_UNSEEN_TOMBSTONES_TOTAL);
        assert_eq!(assert_counters_match(&store), after);

        store
            .unregister(&env_req(0, "gone0", 400), 400)
            .expect("refreshing an existing unseen tombstone needs no new slot");
        assert_eq!(assert_counters_match(&store), after);
    }

    #[test]
    fn unseen_delete_cap_is_per_env_and_never_evicts_live_tombstones() {
        let store = PushStore::new();
        store
            .register(&registration("keep", PrivacyMode::Typed, 100), 100)
            .unwrap();
        for i in 0..MAX_UNSEEN_TOMBSTONES_PER_ENV {
            store
                .unregister(
                    &registration(&format!("gone{i}"), PrivacyMode::Typed, 200),
                    200,
                )
                .unwrap();
        }
        assert_eq!(unseen_count(&store), MAX_UNSEEN_TOMBSTONES_PER_ENV);
        let before = assert_counters_match(&store);
        let refused = store.unregister(&registration("extra", PrivacyMode::Typed, 250), 250);
        assert_eq!(refused.unwrap_err(), ApiError::Capacity);
        assert_eq!(assert_counters_match(&store), before);
        assert_eq!(
            store
                .register(&registration("gone0", PrivacyMode::Typed, 150), 300)
                .unwrap_err(),
            ApiError::Conflict("stale_mutation"),
            "no live tombstone was evicted"
        );

        store
            .unregister(&registration("keep", PrivacyMode::Generic, 300), 300)
            .expect("a registered token deletes even with the unseen pool full");
        assert!(store.wake_route(ENV).is_none());
        store
            .register(&registration("gone0", PrivacyMode::Typed, 400), 400)
            .expect("a newer register converts an unseen tombstone back");
        assert_eq!(
            assert_counters_match(&store),
            counts(1, 1, MAX_UNSEEN_TOMBSTONES_PER_ENV - 1)
        );
    }

    #[test]
    fn reregistering_a_retired_token_reuses_its_slot() {
        let store = PushStore::new();
        for i in 0..MAX_REGISTRATIONS_PER_ENV {
            store
                .register(&env_req(0, &format!("t{i}"), 100), 100)
                .unwrap();
        }
        for i in 0..MAX_REGISTRATIONS_PER_ENV {
            store
                .unregister(&env_req(0, &format!("t{i}"), 200), 200)
                .unwrap();
        }
        assert_eq!(
            assert_counters_match(&store),
            counts(0, MAX_REGISTRATIONS_PER_ENV, 0)
        );
        for i in 0..MAX_REGISTRATIONS_PER_ENV {
            store
                .register(&env_req(0, &format!("t{i}"), 300), 300)
                .unwrap();
        }
        assert_eq!(
            assert_counters_match(&store),
            counts(MAX_REGISTRATIONS_PER_ENV, 0, 0)
        );
    }

    #[test]
    fn env_slot_cap_counts_registrations_and_retired_tombstones() {
        let store = PushStore::new();
        let fresh = |i: usize, at| env_req(0, &format!("t{i}"), at);
        for round in 0..MAX_SLOTS_PER_ENV / MAX_REGISTRATIONS_PER_ENV {
            let base = round * MAX_REGISTRATIONS_PER_ENV;
            for i in base..base + MAX_REGISTRATIONS_PER_ENV {
                store.register(&fresh(i, 100), 100).unwrap();
            }
            for i in base..base + MAX_REGISTRATIONS_PER_ENV {
                store.unregister(&fresh(i, 200), 200).unwrap();
            }
        }
        let before = assert_counters_match(&store);
        assert_eq!(before.retired, MAX_SLOTS_PER_ENV);
        assert_eq!(
            store.register(&fresh(1_000, 300), 300).unwrap_err(),
            ApiError::Capacity
        );
        assert_eq!(assert_counters_match(&store), before);
        store
            .register(&fresh(1_000, 300), 200 + TOMBSTONE_MIN_TTL_MS)
            .expect("expiry frees the slots");
    }

    #[test]
    fn tombstone_counters_follow_expiry_conversion_and_env_removal() {
        let store = PushStore::new();
        store.register(&env_req(0, "a", 100), 100).unwrap();
        store.unregister(&env_req(0, "a", 200), 200).unwrap();
        store.unregister(&env_req(0, "b", 200), 200).unwrap();
        assert_eq!(assert_counters_match(&store), counts(0, 1, 1));

        store.register(&env_req(0, "a", 300), 300).unwrap();
        assert_eq!(
            assert_counters_match(&store),
            counts(1, 0, 1),
            "a retired tombstone converts back in place"
        );
        store.register(&env_req(0, "b", 300), 300).unwrap();
        assert_eq!(
            assert_counters_match(&store),
            counts(2, 0, 0),
            "an unseen tombstone is replaced by a registration"
        );

        store.unregister(&env_req(0, "a", 400), 400).unwrap();
        store.unregister(&env_req(0, "q", 400), 400).unwrap();
        assert_eq!(assert_counters_match(&store), counts(1, 1, 1));
        store
            .register(&env_req(0, "c", 500), 400 + TOMBSTONE_MIN_TTL_MS)
            .unwrap();
        assert_eq!(
            assert_counters_match(&store),
            counts(2, 0, 0),
            "expiry sweeps both pools"
        );

        store.register(&env_req(1, "x", 100), 100).unwrap();
        store.unregister(&env_req(1, "x", 200), 200).unwrap();
        store.unregister(&env_req(1, "y", 200), 200).unwrap();
        assert_eq!(assert_counters_match(&store), counts(2, 1, 1));
        store
            .register(&env_req(1, "z", 500), 200 + PIN_IDLE_TTL_MS)
            .unwrap();
        assert_eq!(
            assert_counters_match(&store),
            counts(3, 0, 0),
            "an idle env removed with its unswept tombstones"
        );
    }

    #[test]
    fn full_unseen_pool_reclaims_expired_tombstones_in_untouched_envs() {
        let store = PushStore::new();
        let flood_envs = fill_unseen_pool(&store);
        store
            .register(&env_req(flood_envs, "fresh", 100), 100)
            .unwrap();
        store
            .unregister(
                &env_req(flood_envs, "unseen", 300),
                200 + TOMBSTONE_MIN_TTL_MS,
            )
            .expect("expired tombstones in other envs free the pool");
        assert_eq!(assert_counters_match(&store).unseen, 1);
    }

    #[test]
    fn tombstone_outlives_the_last_admissible_delayed_request() {
        let store = PushStore::new();
        let issued = 10 * REGISTRATION_SKEW_MS;
        store
            .register(&registration("tok", PrivacyMode::Typed, issued - 1), issued)
            .unwrap();
        // Received at `now`, issued the maximum admissible skew ahead of it.
        let now = issued - REGISTRATION_SKEW_MS;
        store
            .unregister(&registration("tok", PrivacyMode::Typed, issued), now)
            .unwrap();

        let expires =
            store.inner.lock().unwrap().envs[ENV].retired[&token_key("tok")].expires_at_ms;
        assert!(expires >= now + TOMBSTONE_MIN_TTL_MS);
        assert!(expires >= issued + REGISTRATION_SKEW_MS + TOMBSTONE_SKEW_MARGIN_MS);

        // The latest instant a request issued at `issued - 1` still passes the skew check.
        let boundary = issued - 1 + REGISTRATION_SKEW_MS;
        let delayed = registration("tok", PrivacyMode::Typed, issued - 1);
        assert_eq!(
            store.register(&delayed, boundary).unwrap_err(),
            ApiError::Conflict("stale_mutation")
        );
        assert!(boundary < expires, "the tombstone is still live there");
    }

    #[actix_web::test]
    async fn delayed_register_at_the_skew_boundary_is_rejected_by_the_tombstone() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);
        let issued = T0 + REGISTRATION_SKEW_MS;
        test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(&key, ENV, "tok", PrivacyMode::Typed, T0))
        );
        let (status, _) = test_support::send!(
            app,
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    issued
                ))
        );
        assert_eq!(status, StatusCode::OK);

        let delayed = issued - 1;
        h.clock.advance(delayed + REGISTRATION_SKEW_MS - T0);
        assert_eq!(h.state.now_ms().abs_diff(delayed), REGISTRATION_SKEW_MS);
        let (status, body) = test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(
                    &key,
                    ENV,
                    "tok",
                    PrivacyMode::Typed,
                    delayed
                ))
        );
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::CONFLICT, Some("stale_mutation"))
        );
        assert!(h.state.push.wake_route(ENV).is_none());
    }

    #[actix_web::test]
    async fn full_unseen_pool_returns_503_but_still_deletes_active_tokens_over_http() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);
        let delete = |token: &str| {
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    ENV,
                    token,
                    PrivacyMode::Typed,
                    T0 + 1,
                ))
        };
        test_support::send!(
            app,
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(&key, ENV, "keep", PrivacyMode::Typed, T0))
        );
        for i in 0..MAX_UNSEEN_TOMBSTONES_PER_ENV {
            let (status, _) = test_support::send!(app, delete(&format!("gone{i}")));
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = test_support::send!(app, delete("never-registered"));
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("capacity"))
        );
        assert_eq!(h.state.push.environment_summaries()[ENV].registrations, 1);
        let (status, _) = test_support::send!(app, delete("keep"));
        assert_eq!(status, StatusCode::OK);
        assert!(h.state.push.wake_route(ENV).is_none());
    }

    #[actix_web::test]
    async fn push_token_is_capped_at_512_bytes() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);
        let put = |token: &str| {
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(registration_json(&key, ENV, token, PrivacyMode::Typed, T0))
        };
        let (status, _) = test_support::send!(app, put(&"a".repeat(MAX_PUSH_TOKEN_BYTES)));
        assert_eq!(status, StatusCode::OK);

        let long = "a".repeat(MAX_PUSH_TOKEN_BYTES + 1);
        for request in [
            put(&long),
            TestRequest::delete()
                .uri("/v1/push/registrations")
                .set_json(unregistration_json(
                    &key,
                    ENV,
                    &long,
                    PrivacyMode::Typed,
                    T0 + 1,
                )),
        ] {
            let (status, body) = test_support::send!(app, request);
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::BAD_REQUEST, Some("invalid_push_token"))
            );
        }
        assert_eq!(h.state.push.environment_summaries()[ENV].registrations, 1);
    }

    #[test]
    fn global_registration_cap_is_enforced_and_released() {
        let store = PushStore::new();
        let env_req = |env: usize, token: usize, at| {
            let mut req = registration(&format!("t{token}"), PrivacyMode::Typed, at);
            req.environment_id = format!("env{env}");
            req
        };
        let per_env = MAX_REGISTRATIONS_PER_ENV;
        for i in 0..MAX_REGISTRATIONS_TOTAL {
            store
                .register(&env_req(i / per_env, i % per_env, 1), 1)
                .unwrap();
        }
        assert_eq!(
            store.inner.lock().unwrap().counts.registrations,
            MAX_REGISTRATIONS_TOTAL
        );

        let last_env = (MAX_REGISTRATIONS_TOTAL - 1) / per_env;
        let envs_before = store.inner.lock().unwrap().envs.len();
        assert_eq!(
            store.register(&env_req(last_env + 1, 0, 1), 1).unwrap_err(),
            ApiError::Capacity,
            "a new environment is refused without being created"
        );
        assert_eq!(store.inner.lock().unwrap().envs.len(), envs_before);

        let mut spare = env_req(0, 0, 1);
        spare.push_token = "extra".into();
        assert_eq!(store.register(&spare, 1).unwrap_err(), ApiError::Capacity);
        store
            .register(&env_req(0, 0, 2), 2)
            .expect("upserting an existing token needs no new slot");

        let mut gone = env_req(0, 1, 3);
        gone.environment_id = "env0".into();
        store.unregister(&gone, 3).unwrap();
        assert_eq!(
            store.inner.lock().unwrap().counts.registrations,
            MAX_REGISTRATIONS_TOTAL - 1
        );
        assert_eq!(
            store.register(&spare, 4).unwrap_err(),
            ApiError::Capacity,
            "the deleted token's slot stays reserved for its tombstone"
        );
        store
            .register(&spare, 3 + TOMBSTONE_MIN_TTL_MS)
            .expect("the slot is reusable once the tombstone expires");
        assert_eq!(
            store.inner.lock().unwrap().counts.registrations,
            MAX_REGISTRATIONS_TOTAL
        );
    }

    #[actix_web::test]
    async fn rejects_bad_signature_skew_and_extra_fields() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let key = signing_key(1);
        let put = |body: serde_json::Value| {
            TestRequest::put()
                .uri("/v1/push/registrations")
                .set_json(body)
        };
        let ok =
            |issued_at_ms| registration_json(&key, ENV, "tok", PrivacyMode::Typed, issued_at_ms);

        let mut tampered = ok(T0);
        tampered["push_token"] = json!("other");
        let (status, body) = test_support::send!(app, put(tampered));
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("bad_signature"))
        );

        let mut forged = ok(T0);
        forged["sig_b64"] = json!(sign(&signing_key(9), "akort-push-v2"));
        let (_, body) = test_support::send!(app, put(forged));
        assert_eq!(body["error"], "bad_signature");

        let mut extra = ok(T0);
        extra["title"] = json!("leak");
        let (status, body) = test_support::send!(app, put(extra));
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("unknown_field"))
        );

        let bad_token = registration_json(&key, ENV, "a\nb", PrivacyMode::Typed, T0);
        let (_, body) = test_support::send!(app, put(bad_token));
        assert_eq!(body["error"], "invalid_push_token");

        for (issued, expected) in [
            (T0 + REGISTRATION_SKEW_MS, StatusCode::OK),
            (T0 - REGISTRATION_SKEW_MS, StatusCode::CONFLICT),
            (T0 + REGISTRATION_SKEW_MS + 1, StatusCode::BAD_REQUEST),
            (T0 - REGISTRATION_SKEW_MS - 1, StatusCode::BAD_REQUEST),
        ] {
            let (status, body) = test_support::send!(app, put(ok(issued)));
            assert_eq!(status, expected, "issued_at_ms {issued}");
            match expected {
                StatusCode::BAD_REQUEST => assert_eq!(body["error"], "stale_timestamp"),
                StatusCode::CONFLICT => assert_eq!(body["error"], "stale_mutation"),
                _ => {}
            }
        }
    }

    #[test]
    fn store_bounds_registrations_per_env_and_environments() {
        let store = PushStore::new();
        for i in 0..MAX_REGISTRATIONS_PER_ENV {
            store
                .register(&registration(&format!("t{i}"), PrivacyMode::Typed, 1), 1)
                .unwrap();
        }
        let full = store.register(&registration("one_too_many", PrivacyMode::Typed, 1), 1);
        assert_eq!(full.unwrap_err(), ApiError::Capacity);
        let upsert = store
            .register(&registration("t0", PrivacyMode::Generic, 2), 2)
            .unwrap();
        assert_eq!(upsert.registrations, MAX_REGISTRATIONS_PER_ENV);

        let store = PushStore::new();
        for i in 0..MAX_ENVIRONMENTS {
            let mut req = registration("t", PrivacyMode::Typed, 1);
            req.environment_id = format!("env{i}");
            store.register(&req, 1).unwrap();
        }
        let mut req = registration("t", PrivacyMode::Typed, 1);
        req.environment_id = "overflow".into();
        assert_eq!(store.register(&req, 1).unwrap_err(), ApiError::Capacity);
        let mut existing = registration("t2", PrivacyMode::Typed, 1);
        existing.environment_id = "env0".into();
        assert!(
            store.register(&existing, 1).is_ok(),
            "existing envs still accept tokens"
        );

        let mut gone = registration("t", PrivacyMode::Typed, 2);
        gone.environment_id = "env1".into();
        store.unregister(&gone, 2).unwrap();
        assert_eq!(
            store.register(&req, 3).unwrap_err(),
            ApiError::Capacity,
            "an emptied env keeps its slot while pinned"
        );
        assert!(
            store.register(&req, 2 + PIN_IDLE_TTL_MS).is_ok(),
            "idle pins are reclaimed under pressure"
        );
    }

    fn wake_target(platform: Platform, token: &str) -> PushTarget {
        PushTarget {
            platform,
            push_token: token.into(),
        }
    }

    fn wake_payload() -> WakeupPayload {
        WakeupPayload {
            environment_id: "e".into(),
            wake_kind: WakeKind::NeedsYou,
            opaque_nonce: "nonce_nonce_nonce".into(),
        }
    }

    fn p256_pem() -> String {
        let doc =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        pem::encode(&pem::Pem::new("PRIVATE KEY", doc.as_ref().to_vec()))
    }

    fn apns_config(pem: String) -> ApnsConfig {
        ApnsConfig {
            key_id: "KEY123".into(),
            team_id: "TEAM456".into(),
            topic: "dev.akort.app".into(),
            private_key_pem: pem,
            base_url: "http://127.0.0.1:9".into(),
            push_type: ApnsPushType::Alert,
        }
    }

    fn fcm_config(pem: String) -> FcmConfig {
        FcmConfig {
            project_id: "p".into(),
            client_email: "c@p.iam.gserviceaccount.com".into(),
            private_key_pem: pem,
            token_url: "http://127.0.0.1:9/token".into(),
            base_url: "http://127.0.0.1:9".into(),
        }
    }

    #[actix_web::test]
    async fn unconfigured_sinks_are_not_ready_and_fail_closed() {
        let apns_target = wake_target(Platform::Apns, "secret-token");
        let fcm_target = wake_target(Platform::Fcm, "secret-token");
        let sinks: [(Arc<dyn PushSink>, &PushTarget); 4] = [
            (sink_for(PushSinkKind::Apns), &apns_target),
            (sink_for(PushSinkKind::Fcm), &fcm_target),
            (Arc::new(ApnsSink), &apns_target),
            (Arc::new(FcmSink::unconfigured()), &fcm_target),
        ];
        for (sink, target) in sinks {
            assert!(!sink.ready());
            assert_eq!(
                sink.deliver(target, &wake_payload()).await,
                Err(PushError::Unavailable)
            );
        }
        assert!(sink_for(PushSinkKind::Memory).ready());
    }

    #[test]
    fn sink_for_config_fails_closed_without_usable_credentials() {
        let kind = |push_sink, apns, fcm| Config {
            push_sink,
            apns,
            fcm,
            ..Config::default()
        };
        assert!(sink_for_config(&kind(PushSinkKind::Memory, None, None)).ready());
        assert!(!sink_for_config(&kind(PushSinkKind::Apns, None, None)).ready());
        assert!(!sink_for_config(&kind(PushSinkKind::Fcm, None, None)).ready());
        let garbage = pem::encode(&pem::Pem::new("PRIVATE KEY", vec![0; 3]));
        let apns = |pem| Some(apns_config(pem));
        let fcm = |pem| Some(fcm_config(pem));
        assert!(!sink_for_config(&kind(PushSinkKind::Apns, apns(garbage.clone()), None)).ready());
        assert!(!sink_for_config(&kind(PushSinkKind::Fcm, None, fcm(garbage))).ready());
        assert!(sink_for_config(&kind(PushSinkKind::Apns, apns(p256_pem()), None)).ready());
        assert!(
            !sink_for_config(&kind(PushSinkKind::Fcm, None, fcm(p256_pem()))).ready(),
            "an EC key cannot sign RS256"
        );
    }

    #[test]
    fn provider_keys_are_validated_at_construction() {
        for bad in [
            "",
            "not a pem",
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----",
        ] {
            assert_eq!(
                ApnsSink::new(apns_config(bad.into())).unwrap_err(),
                PushConfigError::InvalidPrivateKey
            );
            assert_eq!(
                FcmSink::new(fcm_config(bad.into())).unwrap_err(),
                PushConfigError::InvalidPrivateKey
            );
        }
        let sink = ApnsSink::new(apns_config(p256_pem())).unwrap();
        assert!(sink.ready());
        assert_eq!(format!("{sink:?}"), "ApnsSink { configured: true }");
        for bad_base in ["not a url", "mailto:apns@example.com"] {
            let mut config = apns_config(p256_pem());
            config.base_url = bad_base.into();
            assert_eq!(
                ApnsSink::new(config).unwrap_err(),
                PushConfigError::InvalidBaseUrl
            );
        }
    }

    #[test]
    fn apns_jwt_is_es256_signed_and_cached_until_its_ttl() {
        use ring::signature::KeyPair;
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let public = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, doc.as_ref(), &rng)
            .unwrap()
            .public_key()
            .as_ref()
            .to_vec();
        let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", doc.as_ref().to_vec()));
        let clock = Arc::new(crate::clock::ManualClock::new(1_700_000_000_000));
        let sink = ApnsSink::with_clock(apns_config(pem), clock.clone()).unwrap();
        let inner = sink.inner.as_ref().unwrap();

        let jwt = inner.jwt(None).unwrap();
        let parts: Vec<_> = jwt.split('.').collect();
        let decode = |part: &str| crypto::b64_decode(part).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&decode(parts[0])).unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&decode(parts[1])).unwrap();
        assert_eq!(header, json!({"alg": "ES256", "kid": "KEY123"}));
        assert_eq!(claims, json!({"iss": "TEAM456", "iat": 1_700_000_000u64}));
        let signature = decode(parts[2]);
        assert_eq!(signature.len(), 64, "raw P1363 r||s");
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, &public)
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .expect("signature verifies");

        clock.advance((APNS_JWT_TTL_SECS - 1) * 1000);
        assert_eq!(inner.jwt(None).unwrap(), jwt, "reused within the TTL");
        assert_ne!(
            inner.jwt(Some(&jwt)).unwrap(),
            jwt,
            "a rejected token is re-minted"
        );
        let refreshed = inner.jwt(None).unwrap();
        clock.advance(APNS_JWT_TTL_SECS * 1000);
        assert_ne!(inner.jwt(None).unwrap(), refreshed, "refreshed at the TTL");
    }

    #[test]
    fn retry_policy_bounds_transient_retries_and_reauths_once() {
        let mut policy = RetryPolicy::default();
        let retry = |ms| Step::Retry {
            refresh: false,
            backoff: Some(Duration::from_millis(ms)),
        };
        assert_eq!(policy.next(Attempt::Transient), retry(20));
        assert_eq!(policy.next(Attempt::Transient), retry(50));
        assert_eq!(
            policy.next(Attempt::Transient),
            Step::Done(Err(PushError::Unavailable))
        );

        let mut policy = RetryPolicy::default();
        let reauth = Step::Retry {
            refresh: true,
            backoff: None,
        };
        assert_eq!(policy.next(Attempt::AuthRejected), reauth);
        assert_eq!(
            policy.next(Attempt::AuthRejected),
            Step::Done(Err(PushError::Rejected))
        );

        for (attempt, result) in [
            (Attempt::Delivered, Ok(())),
            (Attempt::InvalidToken, Err(PushError::InvalidToken)),
            (Attempt::Rejected, Err(PushError::Rejected)),
        ] {
            assert_eq!(RetryPolicy::default().next(attempt), Step::Done(result));
        }
    }

    #[test]
    fn push_tokens_that_could_alter_the_request_target_are_invalid() {
        assert!(is_valid_push_token("a1b2c3"));
        assert!(is_valid_push_token("fcm:APA91b-x_y.z"));
        for bad in [
            "",
            ".",
            "..",
            "..\\..\\x",
            "a%2fb",
            "a/b",
            "a?b",
            "a#b",
            "a b",
            "a\tb",
            "a\u{7f}",
            "tök",
            "../x",
        ] {
            assert!(!is_valid_push_token(bad), "{bad:?}");
        }
        assert!(!is_valid_push_token(&"a".repeat(MAX_PUSH_TOKEN_BYTES + 1)));
    }

    #[actix_web::test]
    async fn malformed_or_wrong_platform_targets_never_reach_the_provider() {
        let sink = ApnsSink::new(apns_config(p256_pem())).unwrap();
        let payload = wake_payload();
        assert_eq!(
            sink.deliver(&wake_target(Platform::Apns, "a/../b"), &payload)
                .await,
            Err(PushError::InvalidToken)
        );
        assert_eq!(
            sink.deliver(&wake_target(Platform::Fcm, "abc"), &payload)
                .await,
            Err(PushError::Rejected),
            "a token for another provider is never pruned on APNs' word"
        );
    }

    #[test]
    fn provider_payloads_carry_only_the_opaque_wake_fields() {
        let payload = wake_payload();
        let akort = json!({
            "environment_id": "e",
            "wake_kind": "needs_you",
            "opaque_nonce": "nonce_nonce_nonce",
        });
        assert_eq!(
            apns_payload(ApnsPushType::Background, &payload),
            json!({"aps": {"content-available": 1}, "akort": akort})
        );
        assert_eq!(
            apns_payload(ApnsPushType::Alert, &payload),
            json!({
                "aps": {
                    "alert": {"loc-key": "AKORT_WAKE_NEEDS_YOU"},
                    "content-available": 1,
                    "sound": "default",
                },
                "akort": akort,
            })
        );
        assert_eq!(
            fcm_message("tok", &payload),
            json!({"message": {"token": "tok", "data": akort, "android": {"priority": "HIGH"}}})
        );
        assert!(fcm_error_is_unregistered(&json!({"error": {"details": [
            {"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": "UNREGISTERED"}
        ]}})));
        assert!(!fcm_error_is_unregistered(
            &json!({"error": {"details": [{"errorCode": "INVALID_ARGUMENT"}]}})
        ));
    }

    #[test]
    fn prune_invalid_token_drops_only_that_token_and_keeps_the_pin() {
        let store = PushStore::new();
        for token in ["dead", "live"] {
            store
                .register(&registration(token, PrivacyMode::Typed, 100), 100)
                .unwrap();
        }

        assert!(store.prune_invalid_token(ENV, "dead", 500));
        assert!(!store.prune_invalid_token(ENV, "dead", 500), "already gone");
        assert!(!store.prune_invalid_token("other_env", "live", 500));
        assert_eq!(assert_counters_match(&store), counts(1, 0, 0));
        let route = store.wake_route(ENV).unwrap();
        assert_eq!(route.targets, vec![wake_target(Platform::Test, "live")]);
        assert_eq!(
            store.inner.lock().unwrap().envs[ENV].last_mutation_at_ms,
            500
        );

        assert!(store.prune_invalid_token(ENV, "live", 600));
        assert!(store.wake_route(ENV).is_none());
        let mut other = registration("new", PrivacyMode::Typed, 700);
        other.sender_pub_b64 = "someone-else".into();
        assert_eq!(
            store.register(&other, 700).unwrap_err(),
            ApiError::Conflict("sender_mismatch"),
            "the sender pin survives pruning"
        );
    }

    #[test]
    fn push_error_exposes_only_fixed_codes() {
        for (err, code) in [
            (PushError::Unavailable, "sink_unavailable"),
            (PushError::Rejected, "sink_rejected"),
            (PushError::InvalidToken, "invalid_token"),
        ] {
            assert_eq!(err.code(), code);
            assert_eq!(err.to_string(), code);
        }
        for (err, code) in [
            (PushConfigError::InvalidPrivateKey, "invalid_private_key"),
            (PushConfigError::InvalidBaseUrl, "invalid_base_url"),
            (PushConfigError::HttpClient, "http_client"),
        ] {
            assert_eq!(err.to_string(), code);
        }
    }

    #[test]
    fn wakeup_payload_has_exactly_three_keys() {
        let payload = WakeupPayload {
            environment_id: "env".into(),
            wake_kind: WakeKind::Generic,
            opaque_nonce: "nonce_nonce_nonce".into(),
        };
        let value = serde_json::to_value(&payload).unwrap();
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["environment_id", "opaque_nonce", "wake_kind"]);
    }

    #[actix_web::test]
    async fn memory_sink_records_in_order_and_keeps_only_the_latest() {
        let sink = MemorySink::new();
        let target = PushTarget {
            platform: Platform::Test,
            push_token: "t".into(),
        };
        let payload = |n: usize| WakeupPayload {
            environment_id: "e".into(),
            wake_kind: WakeKind::NeedsYou,
            opaque_nonce: format!("n{n}"),
        };
        sink.deliver(&target, &payload(0)).await.unwrap();
        assert!(sink.ready());
        assert_eq!(sink.deliveries(), vec![(target.clone(), payload(0))]);

        for n in 1..(MAX_MEMORY_DELIVERIES + 5) {
            sink.deliver(&target, &payload(n)).await.unwrap();
        }
        let kept = sink.deliveries();
        assert_eq!(kept.len(), MAX_MEMORY_DELIVERIES);
        assert_eq!(kept[0].1, payload(5));
        assert_eq!(kept.last().unwrap().1, payload(MAX_MEMORY_DELIVERIES + 4));
    }
}
