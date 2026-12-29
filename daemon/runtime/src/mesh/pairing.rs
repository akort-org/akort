//! S2 pairing (`PairingTable`, one bearer per offer) and the signed SPKI rotation records behind `GetHostPins`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use akort_mesh::canon::{self, CanonicalMessage, JoinerKind, PairAadFields};
use akort_mesh::pake::{self, PakeError, PakeKeys, Role, Spake2};
use ed25519_dalek::SigningKey;
use parking_lot::Mutex;
use prost::Message;
use rand::TryRngCore;
use tonic::Status;
use zeroize::Zeroizing;

use super::host_keys::HostKeys;
use super::{
    ChannelBinding, ConnCtx, DeviceGrant, HostIdentity, PeerPin, Scope, ScopeSet, Transport,
};
use crate::error::{Rejection, issue, issue_status};
use crate::identity::Actor;
use crate::mesh::DaemonCore;
use crate::storage::Tx;
use crate::v1;
use akort_proto::v1::IssueCode;

pub const DEFAULT_TTL_SECS: u32 = 10 * 60;
pub const MAX_TTL_SECS: u32 = 30 * 60;
pub const MAX_LIVE_OFFERS: usize = 32;
pub const LOCKOUT_BURNS: usize = 3;
pub const LOCKOUT_WINDOW_MS: u64 = 10 * 60 * 1000;
pub const LOCKOUT_MS: u64 = 15 * 60 * 1000;
pub const MISS_BUDGET: u32 = 10;
pub const MISS_REFILL_MS: u64 = 6_000;
/// Records are re-signed at least this often (S1).
pub const ROTATION_RESIGN_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const ROTATION_VALIDITY_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const PINS_CACHE_MS: u64 = 60_000;
const ROTATION_META: &str = "mesh.spki_rotation";
const LOCATOR_ATTEMPTS: usize = 8;
/// Longest `create_offer` waits for its Mode 2 rendezvous blob to be published.
pub const RENDEZVOUS_PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Shortest TTL a Mode 2 offer may have: the publish deadline plus a margin for the joiner.
pub const MIN_PUBLISHED_TTL_SECS: u32 = RENDEZVOUS_PUBLISH_TIMEOUT.as_secs() as u32 + 20;
/// Reason prefix of the `FAILED_PRECONDITION` returned for pairing on an unbound transport.
pub const CHANNEL_BINDING_REQUIRED: &str = "channel_binding_required";
const DEFAULT_SCOPES: [Scope; 3] = [Scope::Read, Scope::Write, Scope::Answer];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferState {
    Fresh,
    Started,
    Finishing,
    Consumed,
    Burned,
}

fn gone() -> Status {
    Status::not_found("pairing offer not found")
}

fn failed() -> Status {
    Status::permission_denied("pairing failed")
}

fn pake_status(error: PakeError) -> Status {
    match error {
        PakeError::Rng => Status::internal("system randomness unavailable"),
        _ => failed(),
    }
}

fn key32(bytes: &[u8]) -> Result<[u8; 32], Status> {
    bytes
        .try_into()
        .map_err(|_| Status::invalid_argument("expected a 32-byte key"))
}

fn random_hex(len: usize) -> Result<String, Status> {
    let mut bytes = Zeroizing::new(vec![0u8; len]);
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| Status::internal("system randomness unavailable"))?;
    Ok(hex::encode(&*bytes))
}

fn now_ms(daemon: &DaemonCore) -> u64 {
    daemon.now().timestamp_millis().max(0) as u64
}

fn host_keys(daemon: &DaemonCore) -> Result<Arc<HostKeys>, Status> {
    daemon
        .mesh()
        .host_keys()
        .ok_or_else(|| Status::unavailable("mesh host identity is not loaded"))
}

fn joiner_kind(raw: Option<i32>) -> Result<JoinerKind, Status> {
    match raw.map(v1::PairingJoinerKind::try_from) {
        None | Some(Ok(v1::PairingJoinerKind::Device)) => Ok(JoinerKind::Device),
        Some(Ok(v1::PairingJoinerKind::Daemon)) => Ok(JoinerKind::Daemon),
        Some(Err(_)) => Err(Status::invalid_argument("unknown joiner kind")),
    }
}

fn joiner_kind_proto(kind: JoinerKind) -> i32 {
    match kind {
        JoinerKind::Device => v1::PairingJoinerKind::Device as i32,
        JoinerKind::Daemon => v1::PairingJoinerKind::Daemon as i32,
    }
}

/// Who may finish a started pairing: the same direct connection, or the same Mode 2 tunnel session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairSource {
    Direct(ChannelBinding),
    Mode2([u8; 32]),
}

/// The path a pairing runs on: who may finish it and what the AAD binds (S2 `path_binding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairPath {
    pub source: PairSource,
    pub path_binding: [u8; 32],
    pub tls_spki_sha256: [u8; 32],
    /// Only direct (local or TLS) device joiners receive a bearer.
    pub direct_bearer: bool,
}

impl PairPath {
    /// Direct pairing needs a TLS exporter: unbound local transports cannot tell two connections apart.
    pub fn of(ctx: &ConnCtx, served_spki: [u8; 32]) -> Result<Self, Status> {
        match (ctx.transport, ctx.binding) {
            (Transport::Tls, ChannelBinding::TlsExporter(hash)) => Ok(Self {
                source: PairSource::Direct(ctx.binding),
                path_binding: hash,
                tls_spki_sha256: served_spki,
                direct_bearer: true,
            }),
            _ => Err(Status::failed_precondition(format!(
                "{CHANNEL_BINDING_REQUIRED}: pairing requires a TLS or Mode 2 channel binding"
            ))),
        }
    }

    /// Mode 2 tunnel pairing; node ids are `tunnel::node_id_from_pub` of each side's ephemeral node key.
    pub fn mode2(
        session_id: &str,
        joiner_node_id: &str,
        origin_node_id: &str,
        origin_direct_spki: [u8; 32],
    ) -> Self {
        let path_binding =
            canon::pair_path_binding_mode2(session_id, joiner_node_id, origin_node_id);
        Self {
            source: PairSource::Mode2(path_binding),
            path_binding,
            tls_spki_sha256: origin_direct_spki,
            direct_bearer: false,
        }
    }
}

/// The S2 AAD as both sides rebuild it: the joiner from its own observed SPKI and binding.
pub fn pair_aad(
    context: &v1::PairingContext,
    tls_spki_sha256: &[u8; 32],
    path_binding: &[u8; 32],
) -> Result<CanonicalMessage, Status> {
    let scopes: Vec<&str> = context.scopes.iter().map(String::as_str).collect();
    Ok(canon::pair_aad(&PairAadFields {
        offer_id: &context.offer_id,
        origin_env_id: &context.origin_env_id,
        origin_ed25519_pub: &key32(&context.origin_ed25519_pub)?,
        origin_noise_x25519_pub: &key32(&context.origin_noise_x25519_pub)?,
        origin_sealing_x25519_pub: &key32(&context.origin_sealing_x25519_pub)?,
        tls_spki_sha256,
        audience: &context.audience,
        scopes: &scopes,
        expires_at_ms: context.expires_at_ms,
        joiner_kind: joiner_kind(context.joiner_kind)?,
        path_binding,
    }))
}

/// Mode 2 addressing a QR carries; set by the coordination tunnel while Mode 2 is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCoordination {
    pub coordination_url: String,
    pub origin_node_pub: Vec<u8>,
}

struct Offer {
    context: v1::PairingContext,
    locator: String,
    coordination: Option<QrCoordination>,
    qr_secret: Zeroizing<[u8; pake::QR_SECRET_LEN]>,
    typed_secret: Zeroizing<Vec<u8>>,
    principal_id: String,
    state: State,
}

enum State {
    Fresh,
    /// `keys` stays `None` until `pB` is computed, so a finish racing the start finds nothing to claim.
    Started {
        attempt_id: String,
        source: PairSource,
        keys: Option<Box<PakeKeys>>,
    },
    Finishing,
    Consumed,
    Burned,
}

impl State {
    fn public(&self) -> OfferState {
        match self {
            State::Fresh => OfferState::Fresh,
            State::Started { .. } => OfferState::Started,
            State::Finishing => OfferState::Finishing,
            State::Consumed => OfferState::Consumed,
            State::Burned => OfferState::Burned,
        }
    }
}

enum Selector {
    Offer(String),
    Locator(String),
}

struct Started {
    attempt_id: String,
    context: v1::PairingContext,
    secret: Zeroizing<Vec<u8>>,
    salt: Vec<u8>,
}

struct Claimed {
    keys: PakeKeys,
    context: v1::PairingContext,
    principal_id: String,
}

struct Inner {
    offers: HashMap<String, Offer>,
    locators: HashMap<String, String>,
    attempts: VecDeque<(u64, String)>,
    /// Started offers not yet settled, by deadline: a lockout guess only if still unsettled then.
    in_flight: HashMap<String, u64>,
    locked_until_ms: u64,
    miss_tokens: u32,
    miss_refilled_ms: u64,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            offers: HashMap::new(),
            locators: HashMap::new(),
            attempts: VecDeque::new(),
            in_flight: HashMap::new(),
            locked_until_ms: 0,
            miss_tokens: MISS_BUDGET,
            miss_refilled_ms: 0,
        }
    }
}

impl Inner {
    /// Counts attempts abandoned past their deadline, then the global lockout, then drops expired offers.
    fn gate(&mut self, now: u64) -> Result<(), Status> {
        self.count_lapsed(now);
        if now < self.locked_until_ms {
            return Err(Status::unavailable(
                "pairing is disabled after repeated failed attempts",
            ));
        }
        self.offers
            .retain(|_, offer| now < offer.context.expires_at_ms);
        let offers = &self.offers;
        self.locators
            .retain(|_, offer_id| offers.contains_key(offer_id));
        Ok(())
    }

    fn budget(&mut self, now: u64) -> Result<(), Status> {
        let earned = now.saturating_sub(self.miss_refilled_ms) / MISS_REFILL_MS;
        if earned > 0 {
            self.miss_tokens = self
                .miss_tokens
                .saturating_add(earned.min(u64::from(MISS_BUDGET)) as u32)
                .min(MISS_BUDGET);
            self.miss_refilled_ms = now;
        }
        match self.miss_tokens {
            0 => Err(Status::resource_exhausted(
                "pairing attempt budget exhausted",
            )),
            _ => Ok(()),
        }
    }

    fn miss(&mut self) -> Status {
        self.miss_tokens = self.miss_tokens.saturating_sub(1);
        gone()
    }

    /// An attempt still unsettled at its offer's deadline was abandoned: it counts as a guess then.
    fn count_lapsed(&mut self, now: u64) {
        let mut lapsed: Vec<(u64, String)> = self
            .in_flight
            .iter()
            .filter(|(_, deadline)| now >= **deadline)
            .map(|(offer_id, deadline)| (*deadline, offer_id.clone()))
            .collect();
        lapsed.sort();
        // Each counts at its own deadline, in that deadline's window: old expirations never pile into today's.
        // Every gate runs this first, so counts still arrive in time order.
        for (deadline, offer_id) in lapsed {
            self.in_flight.remove(&offer_id);
            if let Some(offer) = self.offers.get_mut(&offer_id)
                && matches!(offer.state, State::Started { .. })
            {
                offer.state = State::Burned;
            }
            self.count_attempt(&offer_id, deadline);
        }
    }

    /// One guess per failed or abandoned attempt; in-flight starts never count, so concurrent valid pairings can't trip it.
    fn count_attempt(&mut self, offer_id: &str, now: u64) {
        self.attempts.push_back((now, offer_id.to_owned()));
        while self
            .attempts
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) >= LOCKOUT_WINDOW_MS)
        {
            self.attempts.pop_front();
        }
        if self.attempts.len() >= LOCKOUT_BURNS {
            self.locked_until_ms = self.locked_until_ms.max(now + LOCKOUT_MS);
            self.attempts.clear();
            tracing::warn!(
                target: "akort::security",
                burns = LOCKOUT_BURNS,
                lockout_ms = LOCKOUT_MS,
                "pairing disabled after repeated failed attempts; owner attention required"
            );
        }
    }

    fn burn(&mut self, offer_id: &str, now: u64) {
        let Some(offer) = self.offers.get_mut(offer_id) else {
            return;
        };
        if matches!(offer.state, State::Consumed | State::Burned) {
            return;
        }
        offer.state = State::Burned;
        self.in_flight.remove(offer_id);
        self.count_attempt(offer_id, now);
    }
}

/// Live offers keyed by `offer_id` and `locator`; offers never persist, so a restart burns them.
pub struct PairingTable {
    inner: Mutex<Inner>,
    pins: Mutex<Option<(u64, v1::HostPins)>>,
    /// Bumped by every rotation step; a pins read computed under an older generation is not cached.
    pins_generation: std::sync::atomic::AtomicU64,
    coordination: Mutex<Option<QrCoordination>>,
    rendezvous_sink: Mutex<Option<RendezvousSink>>,
}

/// Mode 2 offers go here to have their rendezvous blob published; `create_offer` awaits the reply.
pub type RendezvousSink = tokio::sync::mpsc::UnboundedSender<RendezvousPublish>;
pub type RendezvousPublish = (
    v1::CreatePairingOfferResponse,
    tokio::sync::oneshot::Sender<Result<(), Status>>,
);

impl Default for PairingTable {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for PairingTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingTable")
            .field("live_offers", &self.inner.lock().offers.len())
            .finish_non_exhaustive()
    }
}

impl PairingTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            pins: Mutex::new(None),
            pins_generation: std::sync::atomic::AtomicU64::new(0),
            coordination: Mutex::new(None),
            rendezvous_sink: Mutex::new(None),
        }
    }

    /// Called after each rotation step commits, so `GetHostPins` never serves a superseded record.
    pub fn invalidate_pins(&self) {
        self.pins_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.pins.lock() = None;
    }

    /// Set by the Mode 2 tunnel while it runs; offers minted with coordination are sent here.
    pub fn set_rendezvous_sink(&self, sink: Option<RendezvousSink>) {
        *self.rendezvous_sink.lock() = sink;
    }

    /// Burns the offer only while `attempt_id` is its live, unclaimed start (its pairing session
    /// was torn down); anything else is left alone. It stays in flight, so it counts at its deadline.
    pub fn abandon(&self, offer_id: &str, attempt_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(offer) = inner.offers.get_mut(offer_id)
            && matches!(&offer.state, State::Started { attempt_id: live, .. } if live == attempt_id)
        {
            offer.state = State::Burned;
        }
    }

    /// New offers carry this Mode 2 addressing in their QR; `None` makes them direct-only.
    pub fn set_coordination(&self, coordination: Option<QrCoordination>) {
        *self.coordination.lock() = coordination;
    }

    /// Removes a fresh offer whose QR could never be used (its rendezvous was never published).
    fn withdraw(&self, offer_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(offer) = inner.offers.get(offer_id)
            && matches!(offer.state, State::Fresh)
            && let Some(offer) = inner.offers.remove(offer_id)
        {
            inner.locators.remove(&offer.locator);
        }
    }

    pub fn offer_state(&self, offer_id: &str) -> Option<OfferState> {
        self.inner
            .lock()
            .offers
            .get(offer_id)
            .map(|offer| offer.state.public())
    }

    pub fn is_locked_out(&self, now_ms: u64) -> bool {
        let mut inner = self.inner.lock();
        inner.count_lapsed(now_ms);
        now_ms < inner.locked_until_ms
    }

    fn insert(&self, mut offer: Offer, now: u64) -> Result<Offer, Status> {
        let mut inner = self.inner.lock();
        inner.gate(now)?;
        if inner.offers.len() >= MAX_LIVE_OFFERS {
            return Err(Status::resource_exhausted("too many live pairing offers"));
        }
        for _ in 0..LOCATOR_ATTEMPTS {
            if !inner.locators.contains_key(&offer.locator) {
                let offer_id = offer.context.offer_id.clone();
                inner
                    .locators
                    .insert(offer.locator.clone(), offer_id.clone());
                let shown = Offer {
                    context: offer.context.clone(),
                    locator: offer.locator.clone(),
                    coordination: offer.coordination.clone(),
                    qr_secret: offer.qr_secret.clone(),
                    typed_secret: offer.typed_secret.clone(),
                    principal_id: offer.principal_id.clone(),
                    state: State::Fresh,
                };
                inner.offers.insert(offer_id, offer);
                return Ok(shown);
            }
            let code = pake::TypedCode::generate().map_err(pake_status)?;
            offer.locator = code.locator;
            offer.typed_secret = code.secret;
        }
        Err(Status::resource_exhausted(
            "could not allocate a unique locator",
        ))
    }

    /// Fresh → Started before any SPAKE2 work; a miss is a uniform `not_found` that costs a token.
    fn begin(&self, selector: Selector, source: PairSource, now: u64) -> Result<Started, Status> {
        let attempt_id = random_hex(16)?;
        let mut inner = self.inner.lock();
        inner.gate(now)?;
        inner.budget(now)?;
        let (offer_id, typed) = match selector {
            Selector::Offer(offer_id) => (Some(offer_id), false),
            Selector::Locator(raw) => {
                let found = pake::parse_locator(&raw)
                    .ok()
                    .and_then(|locator| inner.locators.get(&locator).cloned());
                (found, true)
            }
        };
        let Some(offer) = offer_id.and_then(|id| inner.offers.get_mut(&id)) else {
            return Err(inner.miss());
        };
        if !matches!(offer.state, State::Fresh) || now >= offer.context.expires_at_ms {
            return Err(inner.miss());
        }
        offer.state = State::Started {
            attempt_id: attempt_id.clone(),
            source,
            keys: None,
        };
        let (secret, salt) = match typed {
            true => (
                offer.typed_secret.clone(),
                pake::pake_salt_typed(&offer.locator),
            ),
            false => (
                Zeroizing::new(offer.qr_secret.to_vec()),
                pake::pake_salt_qr(&offer.context.offer_id),
            ),
        };
        let started = Started {
            attempt_id,
            context: offer.context.clone(),
            secret,
            salt,
        };
        inner.in_flight.insert(
            started.context.offer_id.clone(),
            started.context.expires_at_ms,
        );
        Ok(started)
    }

    fn attach(&self, offer_id: &str, attempt: &str, pake_keys: PakeKeys) -> Result<(), Status> {
        let mut inner = self.inner.lock();
        match inner.offers.get_mut(offer_id).map(|offer| &mut offer.state) {
            Some(State::Started {
                attempt_id, keys, ..
            }) if attempt_id == attempt && keys.is_none() => {
                *keys = Some(Box::new(pake_keys));
                Ok(())
            }
            _ => Err(gone()),
        }
    }

    /// Started → Finishing before any MAC or AEAD work; concurrent, replayed, foreign or late finishes miss.
    fn claim(
        &self,
        offer_id: &str,
        attempt: &str,
        caller: PairSource,
        now: u64,
    ) -> Result<Claimed, Status> {
        let mut inner = self.inner.lock();
        inner.gate(now)?;
        let Some(offer) = inner.offers.get_mut(offer_id) else {
            return Err(gone());
        };
        let claimable = matches!(
            &offer.state,
            State::Started { attempt_id, source, keys: Some(_) }
                if attempt_id == attempt && *source == caller
        ) && now < offer.context.expires_at_ms;
        if !claimable {
            return Err(gone());
        }
        let State::Started {
            keys: Some(keys), ..
        } = std::mem::replace(&mut offer.state, State::Finishing)
        else {
            unreachable!("claimability was checked under the same lock");
        };
        Ok(Claimed {
            keys: *keys,
            context: offer.context.clone(),
            principal_id: offer.principal_id.clone(),
        })
    }

    fn burn(&self, offer_id: &str, now: u64) {
        self.inner.lock().burn(offer_id, now);
    }

    fn consume(&self, offer_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(offer) = inner.offers.get_mut(offer_id) {
            offer.state = State::Consumed;
        }
        inner.in_flight.remove(offer_id);
    }
}

/// Owner-only (S3): mints one offer with a QR secret and a typed code, both shown once.
pub async fn create_offer(
    daemon: &Arc<DaemonCore>,
    actor: &Actor,
    _ctx: &ConnCtx,
    request: v1::CreatePairingOfferRequest,
) -> Result<v1::CreatePairingOfferResponse, Status> {
    let now = now_ms(daemon);
    let keys = host_keys(daemon)?;
    let identity = keys.identity(daemon.environment_id());
    let kind = joiner_kind(request.joiner_kind)?;
    let ttl = request.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if ttl == 0 || ttl > MAX_TTL_SECS {
        return Err(Status::invalid_argument("ttl_secs out of range"));
    }
    let publishes = daemon.mesh().pairing().coordination.lock().is_some()
        && daemon.mesh().pairing().rendezvous_sink.lock().is_some();
    if publishes && ttl < MIN_PUBLISHED_TTL_SECS {
        return Err(Status::invalid_argument(format!(
            "a Mode 2 offer needs ttl_secs >= {MIN_PUBLISHED_TTL_SECS}"
        )));
    }
    let scopes = offer_scopes(&request.requested_scopes)?;
    let offer_id = format!("offer-{}", random_hex(16)?);
    let code = pake::TypedCode::generate().map_err(pake_status)?;
    let context = v1::PairingContext {
        offer_id: offer_id.clone(),
        origin_env_id: identity.env_id.clone(),
        origin_ed25519_pub: identity.ed25519_pub.to_vec(),
        origin_noise_x25519_pub: identity.noise_x25519_pub.to_vec(),
        origin_sealing_x25519_pub: identity.sealing_x25519_pub.to_vec(),
        origin_direct_spki: keys.tls_leaf.spki_sha256.to_vec(),
        audience: request.audience.clone(),
        scopes,
        expires_at_ms: now + u64::from(ttl) * 1000,
        joiner_kind: Some(joiner_kind_proto(kind)),
    };
    let offer = daemon.mesh().pairing().insert(
        Offer {
            context,
            locator: code.locator,
            coordination: daemon.mesh().pairing().coordination.lock().clone(),
            qr_secret: pake::generate_qr_secret().map_err(pake_status)?,
            typed_secret: code.secret,
            principal_id: actor.principal.clone(),
            state: State::Fresh,
        },
        now,
    )?;
    let response = offer_response(&identity, &offer)?;
    let sink = match offer.coordination {
        Some(_) => daemon.mesh().pairing().rendezvous_sink.lock().clone(),
        None => None,
    };
    if let Some(sink) = sink {
        let (reply, published) = tokio::sync::oneshot::channel();
        let outcome = match sink.send((response.clone(), reply)) {
            Ok(()) => tokio::select! {
                published = published => published.unwrap_or_else(|_| {
                    Err(Status::unavailable("Mode 2 coordination stopped"))
                }),
                _ = daemon.mesh().clock().boottime_deadline(RENDEZVOUS_PUBLISH_TIMEOUT) => {
                    Err(Status::unavailable("rendezvous publish timed out"))
                }
            },
            Err(_) => Err(Status::unavailable("Mode 2 coordination stopped")),
        };
        let outcome = outcome.and_then(|()| {
            if now_ms(daemon) < offer.context.expires_at_ms {
                Ok(())
            } else {
                Err(Status::deadline_exceeded(
                    "the offer expired while it was published",
                ))
            }
        });
        if let Err(status) = outcome {
            daemon.mesh().pairing().withdraw(&offer.context.offer_id);
            return Err(Status::unavailable(format!(
                "pairing offer not published: {}",
                status.message()
            )));
        }
    }
    Ok(response)
}

fn offer_scopes(requested: &[String]) -> Result<Vec<String>, Status> {
    let scopes = match requested.is_empty() {
        true => DEFAULT_SCOPES.to_vec(),
        false => requested
            .iter()
            .map(|raw| {
                Scope::parse(raw)
                    .ok_or_else(|| Status::invalid_argument(format!("unknown scope {raw:?}")))
            })
            .collect::<Result<_, _>>()?,
    };
    let mut names: Vec<String> = Scope::ALL
        .into_iter()
        .filter(|scope| scopes.contains(scope))
        .map(|scope| scope.as_str().to_owned())
        .collect();
    names.sort();
    Ok(names)
}

fn offer_response(
    identity: &HostIdentity,
    offer: &Offer,
) -> Result<v1::CreatePairingOfferResponse, Status> {
    let context = &offer.context;
    let mode2 = offer.coordination.as_ref();
    let typed_code = pake::format_typed_code(&pake::TypedCode {
        locator: offer.locator.clone(),
        secret: offer.typed_secret.clone(),
    })
    .map_err(pake_status)?;
    Ok(v1::CreatePairingOfferResponse {
        offer: Some(v1::PairingOffer {
            offer_id: context.offer_id.clone(),
            origin_env_id: context.origin_env_id.clone(),
            origin_ed25519_pub: context.origin_ed25519_pub.clone(),
            origin_x25519_pub: context.origin_noise_x25519_pub.clone(),
            tls_spki_sha256: hex::encode(&context.origin_direct_spki),
            audience: context.audience.clone(),
            allowed_scopes: context.scopes.clone(),
            expires_at: canon::timestamp_from_ms(context.expires_at_ms).ok(),
            spake2_salt: pake::pake_salt_qr(&context.offer_id),
            origin_sealing_x25519_pub: context.origin_sealing_x25519_pub.clone(),
            locator: offer.locator.clone(),
        }),
        secret: offer.qr_secret.to_vec(),
        typed_code,
        qr: Some(v1::PairingQr {
            offer_id: context.offer_id.clone(),
            origin_env_id: identity.env_id.clone(),
            origin_ed25519_pub: identity.ed25519_pub.to_vec(),
            origin_noise_x25519_pub: identity.noise_x25519_pub.to_vec(),
            origin_sealing_x25519_pub: identity.sealing_x25519_pub.to_vec(),
            tls_spki_sha256: context.origin_direct_spki.clone(),
            coordination_url: mode2.map(|c| c.coordination_url.clone()),
            origin_node_pub: mode2.map(|c| c.origin_node_pub.clone()),
            secret: offer.qr_secret.to_vec(),
            locator: mode2.map(|_| offer.locator.clone()),
        }),
        rendezvous_handle: mode2.map(|_| canon::rendezvous_handle(&offer.locator)),
    })
}

/// Pre-auth `PairStart` on a direct connection.
pub async fn pair_start(
    daemon: &Arc<DaemonCore>,
    ctx: &ConnCtx,
    request: v1::PairStartRequest,
) -> Result<v1::PairStartResponse, Status> {
    let path = PairPath::of(ctx, host_keys(daemon)?.tls_leaf.spki_sha256)?;
    pair_start_on(daemon, path, request).await
}

/// `PairStart` on any path: claims the offer, then answers with `pB`, `cB` and the context `cB` covers.
pub async fn pair_start_on(
    daemon: &Arc<DaemonCore>,
    path: PairPath,
    request: v1::PairStartRequest,
) -> Result<v1::PairStartResponse, Status> {
    use v1::pair_start_request::Offer as Sel;
    let now = now_ms(daemon);
    let selector = match request.offer {
        Some(Sel::OfferId(offer_id)) => Selector::Offer(offer_id),
        Some(Sel::Locator(locator)) => Selector::Locator(locator),
        None => return Err(Status::invalid_argument("offer_id or locator is required")),
    };
    let table = daemon.mesh().pairing();
    let started = table.begin(selector, path.source, now)?;
    let offer_id = started.context.offer_id.clone();
    let answered = async {
        crate::failpoint_async!(daemon.mesh(), super::failpoint::Point::PairAfterStart)?;
        let kind = joiner_kind(started.context.joiner_kind)?;
        let w = pake::password_scalar(&started.secret, &started.salt).map_err(pake_status)?;
        let (spake, p_b) = Spake2::start(Role::Origin, &w).map_err(pake_status)?;
        let aad = pair_aad(&started.context, &path.tls_spki_sha256, &path.path_binding)?;
        let pake_keys = spake
            .finish(
                &pake::identity_a(kind),
                &pake::identity_b(&started.context.origin_env_id),
                &request.p_a,
                &aad,
            )
            .map_err(pake_status)?;
        let c_b = pake_keys.confirm_mine.to_vec();
        table.attach(&offer_id, &started.attempt_id, pake_keys)?;
        Ok::<_, Status>((p_b, c_b))
    }
    .await;
    match answered {
        Ok((p_b, c_b)) => Ok(v1::PairStartResponse {
            attempt_id: started.attempt_id,
            p_b,
            c_b,
            context: Some(started.context),
        }),
        Err(status) => {
            table.burn(&offer_id, now);
            Err(status)
        }
    }
}

/// Pre-auth `PairFinish` on a direct connection.
pub async fn pair_finish(
    daemon: &Arc<DaemonCore>,
    ctx: &ConnCtx,
    request: v1::PairFinishRequest,
) -> Result<v1::PairFinishResponse, Status> {
    let path = PairPath::of(ctx, host_keys(daemon)?.tls_leaf.spki_sha256)?;
    pair_finish_on(daemon, path, request).await
}

/// `PairFinish` on any path: exactly one caller per offer reaches the writer; any failure after the claim burns it.
pub async fn pair_finish_on(
    daemon: &Arc<DaemonCore>,
    path: PairPath,
    request: v1::PairFinishRequest,
) -> Result<v1::PairFinishResponse, Status> {
    let now = now_ms(daemon);
    let keys = host_keys(daemon)?;
    let table = daemon.mesh().pairing();
    let claimed = table.claim(&request.offer_id, &request.attempt_id, path.source, now)?;
    match admit(daemon, &keys, &path, &claimed, &request, now).await {
        Ok(response) => {
            table.consume(&request.offer_id);
            Ok(response)
        }
        Err(status) => {
            table.burn(&request.offer_id, now_ms(daemon));
            Err(status)
        }
    }
}

enum Admission {
    Device {
        grant: DeviceGrant,
        label: String,
        platform_key: String,
    },
    Daemon(PeerPin),
}

impl Admission {
    fn from_join(claimed: &Claimed, join: &v1::PairingJoin) -> Result<Self, Status> {
        let kind = joiner_kind(claimed.context.joiner_kind)?;
        if joiner_kind(join.joiner_kind)? != kind {
            return Err(failed());
        }
        let ed25519_pub = key32(&join.ed25519_pub)?;
        let noise_x25519_pub = key32(&join.noise_x25519_pub)?;
        match kind {
            JoinerKind::Device => {
                let device = join
                    .device
                    .as_ref()
                    .filter(|device| !device.device_id.trim().is_empty())
                    .ok_or_else(|| Status::invalid_argument("device identity is required"))?;
                if !join.sealing_x25519_pub.is_empty() {
                    return Err(Status::invalid_argument(
                        "device joiners carry no sealing key",
                    ));
                }
                let scopes: Vec<Scope> = claimed
                    .context
                    .scopes
                    .iter()
                    .filter_map(|name| Scope::parse(name))
                    .collect();
                Ok(Admission::Device {
                    grant: DeviceGrant {
                        device_id: device.device_id.clone(),
                        principal_id: claimed.principal_id.clone(),
                        ed25519_pub,
                        x25519_pub: noise_x25519_pub,
                        scopes: ScopeSet::of(&scopes),
                        revoked: false,
                    },
                    label: device_label(device),
                    platform_key: device.platform_key.clone(),
                })
            }
            JoinerKind::Daemon => {
                if join.sealing_x25519_pub.is_empty() {
                    return Err(Status::invalid_argument(
                        "daemon joiners must provide sealing_x25519_pub",
                    ));
                }
                let env_id = join
                    .daemon_env_id
                    .clone()
                    .filter(|env| !env.is_empty() && *env != claimed.context.origin_env_id)
                    .ok_or_else(|| Status::invalid_argument("daemon_env_id is required"))?;
                Ok(Admission::Daemon(PeerPin {
                    env_id,
                    ed25519_pub,
                    noise_x25519_pub,
                    sealing_x25519_pub: key32(&join.sealing_x25519_pub)?,
                    revoked: false,
                }))
            }
        }
    }

    fn cert(&self, issuer: &SigningKey, issuer_env_id: &str, issued_at_ms: u64) -> v1::DeviceCert {
        let (device_id, principal_id, ed25519_pub, x25519_pub, scopes) = match self {
            Admission::Device { grant, .. } => (
                grant.device_id.clone(),
                grant.principal_id.clone(),
                grant.ed25519_pub,
                grant.x25519_pub,
                Scope::ALL
                    .into_iter()
                    .filter(|scope| grant.scopes.contains(*scope))
                    .map(|scope| scope.as_str().to_owned())
                    .collect::<Vec<_>>(),
            ),
            Admission::Daemon(pin) => (
                format!("{}{}", super::PEER_DEVICE_PREFIX, pin.env_id),
                format!("{}{}", super::PEER_DEVICE_PREFIX, pin.env_id),
                pin.ed25519_pub,
                pin.noise_x25519_pub,
                Vec::new(),
            ),
        };
        let signature = canon::sign(
            issuer,
            &canon::device_cert(&canon::DeviceCertFields {
                device_id: &device_id,
                principal_id: &principal_id,
                issuer_env_id,
                ed25519_pub: &ed25519_pub,
                x25519_pub: &x25519_pub,
                scopes: scopes.iter().map(String::as_str).collect(),
                issued_at_ms,
            }),
        );
        v1::DeviceCert {
            device_id,
            principal_id,
            issuer_env_id: issuer_env_id.to_owned(),
            ed25519_pub: ed25519_pub.to_vec(),
            x25519_pub: x25519_pub.to_vec(),
            scopes,
            issued_at_ms,
            issuer_ed25519_sig: signature.to_vec(),
        }
    }

    /// One writer transaction: the key row (or pin), and the bearer verifier kept apart from the public key.
    fn write(
        &self,
        tx: &mut Tx,
        cert: &v1::DeviceCert,
        issuer_ed25519_pub: &[u8; 32],
        verifier: Option<&str>,
    ) -> Result<(), Rejection> {
        match self {
            Admission::Device {
                label,
                platform_key,
                ..
            } => admit_device(tx, cert, issuer_ed25519_pub, label, platform_key, verifier),
            Admission::Daemon(pin) => {
                let live: Option<bool> = tx
                    .sql()
                    .query_row(
                        "SELECT revoked = 0 FROM mesh_peer_pins WHERE env_id = ?1",
                        rusqlite::params![pin.env_id],
                        |row| row.get(0),
                    )
                    .map(Some)
                    .or_else(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        _ => Err(issue(IssueCode::Unsupported)),
                    })?;
                if live == Some(true) {
                    return Err(issue(IssueCode::RevisionConflict));
                }
                super::pin_peer(tx, pin, cert.issued_at_ms as i64)
            }
        }
    }
}

/// The label the owner sees when revoking; an empty one falls back to the platform, then the device id.
fn device_label(device: &v1::DeviceIdentity) -> String {
    match (device.label.trim(), device.platform_key.trim()) {
        ("", "") => format!("device {}", device.device_id.trim()),
        ("", platform) => format!("{platform} device"),
        (label, _) => label.to_owned(),
    }
}

fn cert_key(bytes: &[u8]) -> Result<&[u8; 32], Rejection> {
    bytes
        .try_into()
        .map_err(|_| issue(IssueCode::InvalidArgument))
}

fn device_cert_fields(cert: &v1::DeviceCert) -> Result<canon::DeviceCertFields<'_>, Rejection> {
    let key = cert_key;
    Ok(canon::DeviceCertFields {
        device_id: &cert.device_id,
        principal_id: &cert.principal_id,
        issuer_env_id: &cert.issuer_env_id,
        ed25519_pub: key(&cert.ed25519_pub)?,
        x25519_pub: key(&cert.x25519_pub)?,
        scopes: cert.scopes.iter().map(String::as_str).collect(),
        issued_at_ms: cert.issued_at_ms,
    })
}

/// Verifies the cert inside the writer, then inserts the `device_keys` row bound to the verified fields only.
pub(crate) fn admit_device(
    tx: &mut Tx,
    cert: &v1::DeviceCert,
    issuer_ed25519_pub: &[u8; 32],
    label: &str,
    platform_key: &str,
    verifier: Option<&str>,
) -> Result<(), Rejection> {
    let denied = || issue(IssueCode::PermissionDenied);
    let message = canon::device_cert(&device_cert_fields(cert)?);
    let fields = canon::verify_device_cert(
        message.as_bytes(),
        &cert.issuer_ed25519_sig,
        issuer_ed25519_pub,
    )
    .map_err(|_| denied())?;
    if fields.issuer_env_id != tx.env {
        return Err(denied());
    }
    let scopes = fields
        .scopes
        .iter()
        .map(|name| Scope::parse(name))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(denied)?;
    let grant = DeviceGrant {
        device_id: fields.device_id.to_owned(),
        principal_id: fields.principal_id.to_owned(),
        ed25519_pub: *fields.ed25519_pub,
        x25519_pub: *fields.x25519_pub,
        scopes: ScopeSet::of(&scopes),
        revoked: false,
    };
    super::pairable::ensure_device_pairable(tx, &grant.device_id)?;
    if !super::insert_device_key(
        tx,
        &grant,
        &cert.encode_to_vec(),
        fields.issued_at_ms as i64,
    )? {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let rev = tx
        .get::<v1::Device>(&grant.device_id)
        .map(|existing| crate::ledger::revision(&existing.r#ref))
        .unwrap_or(0)
        + 1;
    let device = v1::Device {
        r#ref: Some(tx.make_ref("devices", &grant.device_id, rev)),
        label: label.to_owned(),
        principal_id: grant.principal_id.clone(),
        platform_key: platform_key.to_owned(),
        paired_at: Some(crate::clock::ts(tx.now)),
        last_seen: Some(crate::clock::ts(tx.now)),
        revoked: false,
    };
    tx.put(device);
    let internal = tx.internal();
    internal.devices_requiring_repair.remove(&grant.device_id);
    match verifier {
        Some(verifier) => {
            internal
                .device_credentials
                .insert(grant.device_id.clone(), verifier.to_owned());
            internal.credential_verifier_version = crate::storage::CREDENTIAL_VERIFIER_VERSION;
        }
        None => {
            internal.device_credentials.remove(&grant.device_id);
        }
    }
    Ok(())
}

async fn admit(
    daemon: &Arc<DaemonCore>,
    keys: &Arc<HostKeys>,
    path: &PairPath,
    claimed: &Claimed,
    request: &v1::PairFinishRequest,
    now: u64,
) -> Result<v1::PairFinishResponse, Status> {
    claimed
        .keys
        .verify_peer_confirmation(&request.c_a)
        .map_err(pake_status)?;
    let join = claimed
        .keys
        .open_from_peer(&request.join_ciphertext)
        .map_err(pake_status)?;
    let join = v1::PairingJoin::decode(join.as_slice())
        .map_err(|_| Status::invalid_argument("malformed pairing join"))?;
    let admission = Admission::from_join(claimed, &join)?;
    let bearer = match (&admission, path.direct_bearer) {
        (Admission::Device { .. }, true) => Some(Zeroizing::new(random_hex(32)?)),
        _ => None,
    };
    let verifier = match (&admission, &bearer) {
        (Admission::Device { grant, .. }, Some(bearer)) => {
            Some(crate::identity::credential_digest(&grant.device_id, bearer))
        }
        _ => None,
    };
    let env_id = daemon.environment_id().to_owned();
    let cert = admission.cert(&keys.ed25519, &env_id, now);
    let signer = keys.ed25519.clone();
    let served = keys.tls_leaf.spki_sha256;
    let identity = keys.identity(env_id.clone());
    let written = cert.clone();
    let pins = daemon
        .host(move |tx| {
            admission.write(tx, &written, &identity.ed25519_pub, verifier.as_deref())?;
            host_pins_in(tx, &signer, &identity, served)
        })
        .await?
        .map_err(issue_status)?;
    let result = v1::PairingResult {
        cert: Some(cert),
        bearer: bearer.as_ref().map(|bearer| bearer.to_string()),
        host_pins: Some(pins),
    };
    let plaintext = Zeroizing::new(result.encode_to_vec());
    Ok(v1::PairFinishResponse {
        result_ciphertext: claimed
            .keys
            .take_sealer()
            .and_then(|sealer| sealer.seal(&plaintext))
            .map(|sealed| sealed.into_bytes())
            .map_err(pake_status)?,
    })
}

/// Pre-auth `GetHostPins`: the signed pins and current rotation record, re-signed in the writer when due.
pub async fn get_host_pins(
    daemon: &Arc<DaemonCore>,
    _ctx: &ConnCtx,
    _request: v1::GetHostPinsRequest,
) -> Result<v1::GetHostPinsResponse, Status> {
    let now = now_ms(daemon);
    let table = daemon.mesh().pairing();
    if let Some((cached_at, pins)) = table.pins.lock().as_ref()
        && now.saturating_sub(*cached_at) < PINS_CACHE_MS
    {
        return Ok(v1::GetHostPinsResponse {
            pins: Some(pins.clone()),
        });
    }
    let generation = table
        .pins_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    let keys = host_keys(daemon)?;
    let signer = keys.ed25519.clone();
    let served = keys.tls_leaf.spki_sha256;
    let identity = keys.identity(daemon.environment_id());
    let pins = daemon
        .host(move |tx| host_pins_in(tx, &signer, &identity, served))
        .await?
        .map_err(issue_status)?;
    let mut cached = table.pins.lock();
    if table
        .pins_generation
        .load(std::sync::atomic::Ordering::SeqCst)
        == generation
    {
        *cached = Some((now, pins.clone()));
    }
    Ok(v1::GetHostPinsResponse { pins: Some(pins) })
}

/// Canonical bytes a client passes to `RotationPolicy::install` with `origin_ed25519_sig`.
pub fn rotation_message(record: &v1::SpkiRotationRecord) -> CanonicalMessage {
    canon::spki_rotation(&rotation_fields(record))
}

fn rotation_fields(record: &v1::SpkiRotationRecord) -> canon::SpkiRotationFields<'_> {
    canon::SpkiRotationFields {
        env_id: &record.env_id,
        rotation_seq: record.rotation_seq,
        current_spki: &record.current_spki,
        current_not_after_ms: record.current_not_after_ms,
        next_spki: record.next_spki.as_deref(),
        next_not_before_ms: record.next_not_before_ms,
        issued_at_ms: record.issued_at_ms,
    }
}

fn meta_issue(_: crate::error::DaemonError) -> Rejection {
    issue(IssueCode::Unsupported)
}

pub(super) fn load_rotation(tx: &Tx) -> Result<Option<v1::SpkiRotationRecord>, Rejection> {
    crate::storage::read_meta(tx.sql(), ROTATION_META)
        .map_err(meta_issue)?
        .map(|stored| {
            hex::decode(stored)
                .ok()
                .and_then(|bytes| v1::SpkiRotationRecord::decode(bytes.as_slice()).ok())
                .ok_or_else(|| issue(IssueCode::Unsupported))
        })
        .transpose()
}

/// Signs `record` as the successor of `previous` and persists it; `rotation_seq` strictly increases.
fn publish_rotation(
    tx: &mut Tx,
    signer: &SigningKey,
    previous: Option<&v1::SpkiRotationRecord>,
    mut record: v1::SpkiRotationRecord,
) -> Result<v1::SpkiRotationRecord, Rejection> {
    record.rotation_seq = previous.map_or(1, |previous| previous.rotation_seq + 1);
    record.issued_at_ms = tx.now.timestamp_millis().max(0) as u64;
    record.origin_ed25519_sig = canon::sign(signer, &rotation_message(&record)).to_vec();
    crate::storage::set_meta(
        tx.sql(),
        ROTATION_META,
        &hex::encode(record.encode_to_vec()),
    )
    .map_err(meta_issue)?;
    Ok(record)
}

/// The record covering `served`: creates, re-signs, finalizes (once `next` is served) or replaces it.
pub fn current_rotation(
    tx: &mut Tx,
    signer: &SigningKey,
    env_id: &str,
    served: [u8; 32],
) -> Result<v1::SpkiRotationRecord, Rejection> {
    let now = tx.now.timestamp_millis().max(0) as u64;
    let stored = load_rotation(tx)?.filter(|record| record.env_id == env_id);
    let fresh = |current: [u8; 32]| v1::SpkiRotationRecord {
        env_id: env_id.to_owned(),
        current_spki: current.to_vec(),
        current_not_after_ms: now + ROTATION_VALIDITY_MS,
        ..Default::default()
    };
    let Some(record) = stored else {
        return publish_rotation(tx, signer, None, fresh(served));
    };
    let serves_current = record.current_spki == served;
    let serves_next = record.next_spki.as_deref() == Some(served.as_slice());
    // Announce and Switch write nothing; reaching `current_not_after` finalizes onto whatever is served.
    let lapsed = !(serves_current || serves_next) || now >= record.current_not_after_ms;
    let resign =
        record.next_spki.is_none() && now >= record.issued_at_ms.saturating_add(ROTATION_RESIGN_MS);
    match lapsed || resign {
        true => publish_rotation(tx, signer, Some(&record), fresh(served)),
        false => Ok(record),
    }
}

/// Explicit Finalize: `current = served` (the announced `next`), no `next`; refused unless a rotation to `served` is in flight.
pub fn finalize_rotation(
    tx: &mut Tx,
    signer: &SigningKey,
    env_id: &str,
    served: [u8; 32],
) -> Result<v1::SpkiRotationRecord, Rejection> {
    let now = tx.now.timestamp_millis().max(0) as u64;
    let record = load_rotation(tx)?
        .filter(|record| {
            record.env_id == env_id && record.next_spki.as_deref() == Some(served.as_slice())
        })
        .ok_or_else(|| issue(IssueCode::InvalidArgument))?;
    let finalized = v1::SpkiRotationRecord {
        env_id: env_id.to_owned(),
        current_spki: served.to_vec(),
        current_not_after_ms: now + ROTATION_VALIDITY_MS,
        ..Default::default()
    };
    publish_rotation(tx, signer, Some(&record), finalized)
}

/// Announce `next` (served from `next_not_before_ms`, `current` retires at `finalize_at_ms`) in the leaf-install tx.
pub fn announce_rotation(
    tx: &mut Tx,
    signer: &SigningKey,
    env_id: &str,
    served: [u8; 32],
    next: [u8; 32],
    next_not_before_ms: u64,
    finalize_at_ms: u64,
) -> Result<v1::SpkiRotationRecord, Rejection> {
    let now = tx.now.timestamp_millis().max(0) as u64;
    let current = current_rotation(tx, signer, env_id, served)?;
    if current.next_spki.is_some()
        || next.as_slice() == current.current_spki.as_slice()
        || next_not_before_ms < now
        || finalize_at_ms <= next_not_before_ms
    {
        return Err(issue(IssueCode::InvalidArgument));
    }
    let announced = v1::SpkiRotationRecord {
        env_id: env_id.to_owned(),
        current_spki: current.current_spki.clone(),
        current_not_after_ms: finalize_at_ms.min(current.current_not_after_ms),
        next_spki: Some(next.to_vec()),
        next_not_before_ms,
        ..Default::default()
    };
    publish_rotation(tx, signer, Some(&current), announced)
}

fn host_pins_in(
    tx: &mut Tx,
    signer: &SigningKey,
    identity: &HostIdentity,
    served: [u8; 32],
) -> Result<v1::HostPins, Rejection> {
    let record = current_rotation(tx, signer, &identity.env_id, served)?;
    let issued_at_ms = tx.now.timestamp_millis().max(0) as u64;
    let signature = canon::sign(
        signer,
        &canon::host_pins(&canon::HostPinsFields {
            env_id: &identity.env_id,
            ed25519_pub: &identity.ed25519_pub,
            noise_x25519_pub: &identity.noise_x25519_pub,
            sealing_x25519_pub: &identity.sealing_x25519_pub,
            origin_direct_spki: &served,
            spki_rotation: rotation_fields(&record),
            spki_rotation_sig: &record.origin_ed25519_sig,
            issued_at_ms,
        }),
    );
    Ok(v1::HostPins {
        env_id: identity.env_id.clone(),
        ed25519_pub: identity.ed25519_pub.to_vec(),
        noise_x25519_pub: identity.noise_x25519_pub.to_vec(),
        sealing_x25519_pub: identity.sealing_x25519_pub.to_vec(),
        origin_direct_spki: served.to_vec(),
        spki_rotation: Some(record),
        issued_at_ms,
        origin_ed25519_sig: signature.to_vec(),
    })
}

/// Canonical bytes of `HostPins` that `canon::verify_host_pins` checks against `origin_ed25519_sig`.
pub fn host_pins_message(pins: &v1::HostPins) -> Result<CanonicalMessage, Status> {
    let record = pins
        .spki_rotation
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("host pins carry no rotation record"))?;
    Ok(canon::host_pins(&canon::HostPinsFields {
        env_id: &pins.env_id,
        ed25519_pub: &key32(&pins.ed25519_pub)?,
        noise_x25519_pub: &key32(&pins.noise_x25519_pub)?,
        sealing_x25519_pub: &key32(&pins.sealing_x25519_pub)?,
        origin_direct_spki: &pins.origin_direct_spki,
        spki_rotation: rotation_fields(record),
        spki_rotation_sig: &record.origin_ed25519_sig,
        issued_at_ms: pins.issued_at_ms,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use akort_mesh::tls::{RotationPolicy, SpkiPolicy};
    use chrono::{Duration, TimeZone, Utc};

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::AkortDaemon;
    use crate::daemon::{DaemonConfig, PeerTransport};
    use crate::mesh::Locality;

    const ENV: &str = "env-origin";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("akort-pair-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Origin {
        daemon: Arc<AkortDaemon>,
        clock: Arc<ManualClock>,
        _dir: TempDir,
    }

    fn origin(label: &str) -> Origin {
        let dir = TempDir::new(label);
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
        ));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_environment(ENV, ENV)
                .with_clock(clock.clone()),
        )
        .expect("open daemon");
        Origin {
            daemon,
            clock,
            _dir: dir,
        }
    }

    fn tls(exporter: u8) -> ConnCtx {
        ConnCtx {
            locality: Locality::Remote,
            transport: Transport::Tls,
            binding: ChannelBinding::TlsExporter([exporter; 32]),
            mesh_peer: None,
            device_static: None,
        }
    }

    fn served(daemon: &AkortDaemon) -> [u8; 32] {
        daemon
            .mesh()
            .host_keys()
            .expect("keys")
            .tls_leaf
            .spki_sha256
    }

    async fn offer(daemon: &Arc<AkortDaemon>, kind: JoinerKind) -> v1::CreatePairingOfferResponse {
        create_offer(
            daemon,
            &Actor::owner(),
            &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(joiner_kind_proto(kind)),
                ..Default::default()
            },
        )
        .await
        .expect("create offer")
    }

    #[derive(Clone, Copy)]
    enum Code<'a> {
        Qr(&'a [u8]),
        Typed(&'a str),
    }

    /// The joiner side of S2, rebuilding the AAD from what it observed itself.
    struct Joiner {
        kind: JoinerKind,
        observed_spki: [u8; 32],
        path_binding: [u8; 32],
    }

    struct Pending {
        keys: Result<PakeKeys, PakeError>,
        finish: v1::PairFinishRequest,
    }

    impl Joiner {
        fn over(ctx: &ConnCtx, observed_spki: [u8; 32], kind: JoinerKind) -> Self {
            Self {
                kind,
                observed_spki,
                path_binding: *ctx.binding.hash().expect("bound"),
            }
        }

        async fn start(
            &self,
            daemon: &Arc<AkortDaemon>,
            ctx: &ConnCtx,
            offer_id: &str,
            code: Code<'_>,
            join: &v1::PairingJoin,
        ) -> Result<Pending, Status> {
            use v1::pair_start_request::Offer as Sel;
            let (secret, salt, selector) = match code {
                Code::Qr(secret) => (
                    secret.to_vec(),
                    pake::pake_salt_qr(offer_id),
                    Sel::OfferId(offer_id.to_owned()),
                ),
                Code::Typed(typed) => {
                    let parsed = pake::parse_typed_code(typed).expect("typed code");
                    (
                        parsed.secret.to_vec(),
                        pake::pake_salt_typed(&parsed.locator),
                        Sel::Locator(typed[..pake::LOCATOR_CHARS].to_ascii_lowercase()),
                    )
                }
            };
            let w = pake::password_scalar(&secret, &salt).expect("w");
            let (spake, p_a) = Spake2::start(Role::Joiner, &w).expect("pA");
            let started = pair_start(
                daemon,
                ctx,
                v1::PairStartRequest {
                    offer: Some(selector),
                    p_a,
                },
            )
            .await?;
            let context = started.context.expect("context");
            let aad = pair_aad(&context, &self.observed_spki, &self.path_binding).expect("aad");
            let keys = spake
                .finish(
                    &pake::identity_a(self.kind),
                    &pake::identity_b(&context.origin_env_id),
                    &started.p_b,
                    &aad,
                )
                .and_then(|keys| keys.verify_peer_confirmation(&started.c_b).map(|()| keys));
            let finish = match &keys {
                Ok(keys) => v1::PairFinishRequest {
                    offer_id: context.offer_id.clone(),
                    attempt_id: started.attempt_id,
                    c_a: keys.confirm_mine.to_vec(),
                    join_ciphertext: keys
                        .take_sealer()
                        .and_then(|sealer| sealer.seal(&join.encode_to_vec()))
                        .map(|sealed| sealed.into_bytes())
                        .expect("seal"),
                },
                Err(_) => v1::PairFinishRequest {
                    offer_id: context.offer_id.clone(),
                    attempt_id: started.attempt_id,
                    c_a: vec![0; 32],
                    join_ciphertext: vec![0; 48],
                },
            };
            Ok(Pending { keys, finish })
        }
    }

    fn device_join(device_id: &str, seed: u8) -> v1::PairingJoin {
        v1::PairingJoin {
            joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
            device: Some(v1::DeviceIdentity {
                device_id: device_id.into(),
                label: "Phone".into(),
                platform_key: "ios".into(),
                ..Default::default()
            }),
            ed25519_pub: SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .to_bytes()
                .to_vec(),
            noise_x25519_pub: vec![seed.wrapping_add(1); 32],
            ..Default::default()
        }
    }

    fn open_result(keys: &PakeKeys, response: &v1::PairFinishResponse) -> v1::PairingResult {
        let plain = keys
            .open_from_peer(&response.result_ciphertext)
            .expect("open result");
        v1::PairingResult::decode(plain.as_slice()).expect("decode result")
    }

    async fn scalar(daemon: &Arc<AkortDaemon>, sql: &'static str) -> i64 {
        daemon
            .host(move |tx| {
                tx.sql()
                    .query_row(sql, [], |row| row.get(0))
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("query")
    }

    #[tokio::test]
    async fn qr_and_typed_codes_pair_devices_with_bearer_verifier_apart_from_public_key() {
        let o = origin("codes");
        let ctx = tls(7);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);

        let by_qr = offer(&o.daemon, JoinerKind::Device).await;
        let qr = by_qr.qr.as_ref().expect("qr");
        let join = device_join("phone-qr", 1);
        let pending = joiner
            .start(&o.daemon, &ctx, &qr.offer_id, Code::Qr(&qr.secret), &join)
            .await
            .expect("start");
        let keys = pending.keys.expect("cB verifies");
        let response = pair_finish(&o.daemon, &ctx, pending.finish)
            .await
            .expect("finish");
        let result = open_result(&keys, &response);
        let bearer = result.bearer.expect("direct TLS device gets a bearer");
        let cert = result.cert.expect("cert");
        let identity = o.daemon.mesh().host_keys().unwrap().identity(ENV);
        canon::verify_device_cert(
            canon::device_cert(&canon::DeviceCertFields {
                device_id: &cert.device_id,
                principal_id: &cert.principal_id,
                issuer_env_id: &cert.issuer_env_id,
                ed25519_pub: &key32(&cert.ed25519_pub).unwrap(),
                x25519_pub: &key32(&cert.x25519_pub).unwrap(),
                scopes: cert.scopes.iter().map(String::as_str).collect(),
                issued_at_ms: cert.issued_at_ms,
            })
            .as_bytes(),
            &cert.issuer_ed25519_sig,
            &identity.ed25519_pub,
        )
        .expect("cert signed by the origin");
        assert_eq!(cert.scopes, vec!["read", "write", "answer"]);
        let pins = result.host_pins.expect("pins");
        canon::verify_host_pins(
            host_pins_message(&pins).unwrap().as_bytes(),
            &pins.origin_ed25519_sig,
            &identity.ed25519_pub,
        )
        .expect("signed host pins");

        let grant = o.daemon.mesh().device_grant("phone-qr").expect("grant");
        assert_eq!(grant.ed25519_pub.to_vec(), join.ed25519_pub);
        let verifier = o
            .daemon
            .read(|s| s.internal.device_credentials.get("phone-qr").cloned());
        assert_eq!(
            verifier,
            Some(crate::identity::credential_digest("phone-qr", &bearer)),
            "the verifier is a digest of the random bearer"
        );
        assert_ne!(
            verifier,
            Some(crate::identity::credential_digest(
                "phone-qr",
                &hex::encode(&join.ed25519_pub)
            )),
            "the public key is never the credential"
        );
        let actor = o
            .daemon
            .authenticate(None, Some("phone-qr"), Some(&bearer), false)
            .expect("bearer authenticates");
        assert_eq!(actor.device, "phone-qr");
        assert_eq!(
            o.daemon.mesh().pairing().offer_state(&qr.offer_id),
            Some(OfferState::Consumed)
        );

        let by_code = offer(&o.daemon, JoinerKind::Device).await;
        let pending = joiner
            .start(
                &o.daemon,
                &ctx,
                &by_code.offer.as_ref().unwrap().offer_id,
                Code::Typed(&by_code.typed_code),
                &device_join("phone-typed", 9),
            )
            .await
            .expect("typed start");
        let keys = pending.keys.expect("typed cB");
        let response = pair_finish(&o.daemon, &ctx, pending.finish)
            .await
            .expect("typed finish");
        assert!(open_result(&keys, &response).bearer.is_some());
        assert_eq!(
            scalar(&o.daemon, "SELECT COUNT(*) FROM device_keys").await,
            2
        );
    }

    #[tokio::test]
    async fn daemon_joiner_is_pinned_without_a_bearer() {
        let o = origin("daemon");
        let ctx = tls(3);
        let created = offer(&o.daemon, JoinerKind::Daemon).await;
        let qr = created.qr.unwrap();
        let join = v1::PairingJoin {
            joiner_kind: Some(v1::PairingJoinerKind::Daemon as i32),
            daemon_env_id: Some("env-peer".into()),
            ed25519_pub: SigningKey::from_bytes(&[4; 32])
                .verifying_key()
                .to_bytes()
                .to_vec(),
            noise_x25519_pub: vec![5; 32],
            sealing_x25519_pub: vec![6; 32],
            ..Default::default()
        };
        let pending = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Daemon)
            .start(&o.daemon, &ctx, &qr.offer_id, Code::Qr(&qr.secret), &join)
            .await
            .unwrap();
        let keys = pending.keys.unwrap();
        let result = open_result(
            &keys,
            &pair_finish(&o.daemon, &ctx, pending.finish).await.unwrap(),
        );
        assert!(result.bearer.is_none());
        assert_eq!(result.cert.unwrap().device_id, "peer:env-peer");
        assert!(o.daemon.mesh().is_live_peer(&crate::mesh::MeshPeer {
            env_id: "env-peer".into(),
            noise_static: [5; 32],
        }));
        assert_eq!(
            scalar(&o.daemon, "SELECT COUNT(*) FROM device_keys").await,
            0
        );
    }

    #[tokio::test]
    async fn wrong_code_burns_the_offer_and_trips_the_global_lockout() {
        let o = origin("lockout");
        let ctx = tls(1);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);
        for attempt in 0..LOCKOUT_BURNS {
            let created = offer(&o.daemon, JoinerKind::Device).await;
            let offer_id = created.qr.unwrap().offer_id;
            let pending = joiner
                .start(
                    &o.daemon,
                    &ctx,
                    &offer_id,
                    Code::Qr(&[0xAA; 32]),
                    &device_join("x", 1),
                )
                .await
                .expect("start succeeds; the origin cannot tell yet");
            assert_eq!(pending.keys.err(), Some(PakeError::ConfirmationMismatch));
            let refused = pair_finish(&o.daemon, &ctx, pending.finish)
                .await
                .unwrap_err();
            assert_eq!(
                refused.code(),
                tonic::Code::PermissionDenied,
                "attempt {attempt}"
            );
            assert_eq!(
                o.daemon.mesh().pairing().offer_state(&offer_id),
                Some(OfferState::Burned),
                "attempt {attempt} burns its offer"
            );
        }
        let now = now_ms(&o.daemon);
        assert!(o.daemon.mesh().pairing().is_locked_out(now));
        let locked = create_offer(
            &o.daemon,
            &Actor::owner(),
            &ctx,
            v1::CreatePairingOfferRequest::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(locked.code(), tonic::Code::Unavailable);
        o.clock.advance(Duration::milliseconds(LOCKOUT_MS as i64));
        offer(&o.daemon, JoinerKind::Device).await;
    }

    #[tokio::test]
    async fn abandoned_wrong_code_starts_trip_the_lockout_and_consumed_offers_refund() {
        let o = origin("abandoned");
        let ctx = tls(1);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);
        for round in 0..LOCKOUT_BURNS + 1 {
            let qr = offer(&o.daemon, JoinerKind::Device).await.qr.unwrap();
            let pending = joiner
                .start(
                    &o.daemon,
                    &ctx,
                    &qr.offer_id,
                    Code::Qr(&qr.secret),
                    &device_join(&format!("ok-{round}"), round as u8),
                )
                .await
                .unwrap();
            pair_finish(&o.daemon, &ctx, pending.finish)
                .await
                .expect("consumed pairings refund");
        }
        assert!(!o.daemon.mesh().pairing().is_locked_out(now_ms(&o.daemon)));
        for attempt in 0..LOCKOUT_BURNS {
            let qr = offer(&o.daemon, JoinerKind::Device).await.qr.unwrap();
            let pending = joiner
                .start(
                    &o.daemon,
                    &ctx,
                    &qr.offer_id,
                    Code::Qr(&[0x55; 32]),
                    &device_join("x", 1),
                )
                .await
                .unwrap();
            assert!(
                pending.keys.is_err(),
                "attempt {attempt}: joiner gives up after cB fails"
            );
        }
        assert!(
            !o.daemon.mesh().pairing().is_locked_out(now_ms(&o.daemon)),
            "an in-flight start is not yet a guess"
        );
        o.clock
            .advance(Duration::seconds(i64::from(DEFAULT_TTL_SECS)));
        assert!(
            o.daemon.mesh().pairing().is_locked_out(now_ms(&o.daemon)),
            "abandoned starts count at their deadline without any PairFinish"
        );
    }

    /// Starts one wrong-code attempt per TTL and abandons it, so each lapses at its own deadline.
    async fn abandon_wrong_code_starts(o: &Origin, ttls: &[u32]) {
        let ctx = tls(1);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);
        for &ttl in ttls {
            let qr = create_offer(
                &o.daemon,
                &Actor::owner(),
                &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
                v1::CreatePairingOfferRequest {
                    joiner_kind: Some(joiner_kind_proto(JoinerKind::Device)),
                    ttl_secs: Some(ttl),
                    ..Default::default()
                },
            )
            .await
            .expect("offer")
            .qr
            .unwrap();
            let pending = joiner
                .start(
                    &o.daemon,
                    &ctx,
                    &qr.offer_id,
                    Code::Qr(&[0x55; 32]),
                    &device_join("x", 1),
                )
                .await
                .expect("start");
            assert!(pending.keys.is_err(), "joiner abandons after cB fails");
        }
    }

    #[tokio::test]
    async fn abandoned_attempts_count_in_their_own_windows() {
        let window = (LOCKOUT_WINDOW_MS / 1000) as u32;
        let spread = origin("lapsed-spread");
        // Deadlines more than a window apart: no window ever holds three.
        abandon_wrong_code_starts(&spread, &[60, 60 + window + 60, 60 + 2 * (window + 60)]).await;
        spread
            .clock
            .advance(Duration::seconds(i64::from(60 + 2 * (window + 60))));
        assert!(
            !spread
                .daemon
                .mesh()
                .pairing()
                .is_locked_out(now_ms(&spread.daemon)),
            "expirations from separate past windows never pile into the current one"
        );
        offer(&spread.daemon, JoinerKind::Device).await;

        let close = origin("lapsed-close");
        abandon_wrong_code_starts(&close, &[60, 120, 180]).await;
        close.clock.advance(Duration::seconds(181));
        assert!(
            close
                .daemon
                .mesh()
                .pairing()
                .is_locked_out(now_ms(&close.daemon)),
            "three abandoned attempts within one window still lock out"
        );
    }

    #[tokio::test]
    async fn concurrent_valid_pairings_never_trip_the_lockout() {
        let o = origin("concurrent-valid");
        let ctx = tls(1);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);
        let mut pending = Vec::new();
        for round in 0..LOCKOUT_BURNS {
            let qr = offer(&o.daemon, JoinerKind::Device).await.qr.unwrap();
            pending.push(
                joiner
                    .start(
                        &o.daemon,
                        &ctx,
                        &qr.offer_id,
                        Code::Qr(&qr.secret),
                        &device_join(&format!("ok-{round}"), round as u8),
                    )
                    .await
                    .expect("overlapping valid start"),
            );
        }
        assert!(!o.daemon.mesh().pairing().is_locked_out(now_ms(&o.daemon)));
        for started in pending {
            pair_finish(&o.daemon, &ctx, started.finish)
                .await
                .expect("each overlapping pairing completes");
        }
        o.clock
            .advance(Duration::seconds(i64::from(DEFAULT_TTL_SECS)));
        assert!(
            !o.daemon.mesh().pairing().is_locked_out(now_ms(&o.daemon)),
            "consumed attempts never count, even past their deadline"
        );
    }

    #[tokio::test]
    async fn a_second_start_on_a_live_attempt_is_refused_and_not_counted() {
        let o = origin("second-start");
        let ctx = tls(1);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);
        let qr = offer(&o.daemon, JoinerKind::Device).await.qr.unwrap();
        let first = joiner
            .start(
                &o.daemon,
                &ctx,
                &qr.offer_id,
                Code::Qr(&qr.secret),
                &device_join("ok", 1),
            )
            .await
            .expect("first start");
        for _ in 0..LOCKOUT_BURNS {
            assert!(
                joiner
                    .start(
                        &o.daemon,
                        &ctx,
                        &qr.offer_id,
                        Code::Qr(&qr.secret),
                        &device_join("ok", 1),
                    )
                    .await
                    .is_err(),
                "one live attempt per offer"
            );
        }
        assert!(!o.daemon.mesh().pairing().is_locked_out(now_ms(&o.daemon)));
        pair_finish(&o.daemon, &ctx, first.finish)
            .await
            .expect("the live attempt still completes");
    }

    #[tokio::test]
    async fn typed_pairing_through_a_mitm_tls_proxy_fails_cb() {
        let o = origin("mitm");
        let ctx = tls(2);
        let created = offer(&o.daemon, JoinerKind::Device).await;
        let proxy = Joiner {
            kind: JoinerKind::Device,
            observed_spki: [0x66; 32],
            path_binding: [0x77; 32],
        };
        let pending = proxy
            .start(
                &o.daemon,
                &ctx,
                &created.offer.unwrap().offer_id,
                Code::Typed(&created.typed_code),
                &device_join("victim", 1),
            )
            .await
            .unwrap();
        assert_eq!(pending.keys.err(), Some(PakeError::ConfirmationMismatch));
    }

    #[tokio::test]
    async fn unbound_handshake_or_early_data_cannot_pair() {
        let o = origin("unbound");
        let created = offer(&o.daemon, JoinerKind::Device).await;
        let offer_id = created.qr.unwrap().offer_id;
        for ctx in [
            ConnCtx {
                binding: ChannelBinding::Unbound,
                ..tls(1)
            },
            ConnCtx {
                transport: Transport::CoordNoise,
                ..tls(1)
            },
            ConnCtx {
                transport: Transport::MeshNoise,
                binding: ChannelBinding::Noise([1; 32]),
                ..tls(1)
            },
            ConnCtx::from_peer_transport(PeerTransport::RemoteTcp),
            ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
            ConnCtx::from_peer_transport(PeerTransport::LoopbackTcp),
            ConnCtx::from_peer_transport(PeerTransport::InProcess),
        ] {
            let refused = pair_start(
                &o.daemon,
                &ctx,
                v1::PairStartRequest {
                    offer: Some(v1::pair_start_request::Offer::OfferId(offer_id.clone())),
                    p_a: vec![4; pake::SHARE_LEN],
                },
            )
            .await
            .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{ctx:?}");
            assert!(
                refused.message().starts_with(CHANNEL_BINDING_REQUIRED),
                "{ctx:?}"
            );
            let finish = pair_finish(&o.daemon, &ctx, v1::PairFinishRequest::default())
                .await
                .unwrap_err();
            assert!(
                finish.message().starts_with(CHANNEL_BINDING_REQUIRED),
                "{ctx:?}"
            );
        }
        assert_eq!(
            o.daemon.mesh().pairing().offer_state(&offer_id),
            Some(OfferState::Fresh)
        );
    }

    #[tokio::test]
    async fn pair_finish_from_another_connection_or_after_expiry_is_refused() {
        let o = origin("binding");
        let ctx = tls(1);
        let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);
        let created = offer(&o.daemon, JoinerKind::Device).await;
        let qr = created.qr.unwrap();
        let pending = joiner
            .start(
                &o.daemon,
                &ctx,
                &qr.offer_id,
                Code::Qr(&qr.secret),
                &device_join("p", 1),
            )
            .await
            .unwrap();
        let foreign = pair_finish(&o.daemon, &tls(2), pending.finish.clone())
            .await
            .unwrap_err();
        assert_eq!(foreign.code(), tonic::Code::NotFound);
        assert_eq!(
            o.daemon.mesh().pairing().offer_state(&qr.offer_id),
            Some(OfferState::Started),
            "a foreign finish claims nothing"
        );
        pair_finish(&o.daemon, &ctx, pending.finish.clone())
            .await
            .expect("owner finishes");
        let replay = pair_finish(&o.daemon, &ctx, pending.finish)
            .await
            .unwrap_err();
        assert_eq!(replay.code(), tonic::Code::NotFound);

        let late = offer(&o.daemon, JoinerKind::Device).await.qr.unwrap();
        let pending = joiner
            .start(
                &o.daemon,
                &ctx,
                &late.offer_id,
                Code::Qr(&late.secret),
                &device_join("q", 2),
            )
            .await
            .unwrap();
        o.clock
            .advance(Duration::seconds(i64::from(DEFAULT_TTL_SECS)));
        let expired = pair_finish(&o.daemon, &ctx, pending.finish)
            .await
            .unwrap_err();
        assert_eq!(expired.code(), tonic::Code::NotFound);
        assert_eq!(
            scalar(&o.daemon, "SELECT COUNT(*) FROM device_keys").await,
            1
        );
    }

    #[tokio::test]
    async fn locators_resolve_case_insensitively_and_misses_spend_the_budget() {
        let o = origin("locator");
        let ctx = tls(1);
        let created = offer(&o.daemon, JoinerKind::Device).await;
        let locator = created.offer.as_ref().unwrap().locator.clone();
        assert_eq!(created.typed_code[..pake::LOCATOR_CHARS], locator);
        let pending = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device)
            .start(
                &o.daemon,
                &ctx,
                "",
                Code::Typed(&created.typed_code),
                &device_join("p", 1),
            )
            .await
            .expect("lower-case locator resolves");
        assert!(pending.keys.is_ok());
        let miss = |locator: String| {
            pair_start(
                &o.daemon,
                &ctx,
                v1::PairStartRequest {
                    offer: Some(v1::pair_start_request::Offer::Locator(locator)),
                    p_a: vec![4; pake::SHARE_LEN],
                },
            )
        };
        assert_eq!(
            miss(locator).await.unwrap_err().code(),
            tonic::Code::NotFound,
            "one attempt per offer"
        );
        for _ in 1..MISS_BUDGET {
            assert_eq!(
                miss("00000000".into()).await.unwrap_err().code(),
                tonic::Code::NotFound
            );
        }
        assert_eq!(
            miss("00000000".into()).await.unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_pair_finish_issues_one_bearer() {
        let o = origin("one-bearer");
        let ctx = tls(1);
        let created = offer(&o.daemon, JoinerKind::Device).await;
        let qr = created.qr.unwrap();
        let pending = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device)
            .start(
                &o.daemon,
                &ctx,
                &qr.offer_id,
                Code::Qr(&qr.secret),
                &device_join("solo", 1),
            )
            .await
            .unwrap();
        let gate = Arc::new(tokio::sync::Barrier::new(16));
        let finishes: Vec<_> = (0..16)
            .map(|i| {
                let daemon = o.daemon.clone();
                let gate = gate.clone();
                let request = pending.finish.clone();
                let caller = if i % 2 == 0 { tls(1) } else { tls(2) };
                tokio::spawn(async move {
                    gate.wait().await;
                    pair_finish(&daemon, &caller, request).await
                })
            })
            .collect();
        let mut successes = 0;
        for finish in finishes {
            match finish.await.expect("join") {
                Ok(_) => successes += 1,
                Err(status) => assert_eq!(status.code(), tonic::Code::NotFound),
            }
        }
        assert_eq!(successes, 1, "exactly one finish wins");
        assert_eq!(
            scalar(&o.daemon, "SELECT COUNT(*) FROM device_keys").await,
            1
        );
        assert_eq!(
            o.daemon.read(|s| s.internal.device_credentials.len()),
            1,
            "exactly one bearer verifier"
        );
    }

    #[tokio::test]
    async fn get_host_pins_serves_a_record_rotation_policy_accepts() {
        let o = origin("pins");
        let pins = get_host_pins(
            &o.daemon,
            &ConnCtx::from_peer_transport(PeerTransport::RemoteTcp),
            v1::GetHostPinsRequest {},
        )
        .await
        .unwrap()
        .pins
        .unwrap();
        let origin_pub = key32(&pins.ed25519_pub).unwrap();
        let record = pins.spki_rotation.clone().unwrap();
        let policy = RotationPolicy::new(ENV, origin_pub);
        assert_eq!(
            policy
                .install(
                    rotation_message(&record).as_bytes(),
                    &record.origin_ed25519_sig
                )
                .unwrap(),
            1
        );
        let now = now_ms(&o.daemon);
        assert!(policy.accepts(&served(&o.daemon), now));
        assert!(!policy.accepts(&[0; 32], now));
        canon::verify_host_pins(
            host_pins_message(&pins).unwrap().as_bytes(),
            &pins.origin_ed25519_sig,
            &origin_pub,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn rotation_records_stay_verifiable_and_retire_the_old_pin() {
        let o = origin("rotation");
        let signer = SigningKey::from_bytes(&[9; 32]);
        let policy = RotationPolicy::new(ENV, signer.verifying_key().to_bytes());
        let (a, b) = ([0xA1; 32], [0xB2; 32]);
        let daemon = &o.daemon;
        let publish = |served: [u8; 32], announce: Option<(u64, u64)>| {
            let signer = signer.clone();
            async move {
                daemon
                    .host(move |tx| match announce {
                        None => current_rotation(tx, &signer, ENV, served),
                        Some((nnb, fin)) => {
                            announce_rotation(tx, &signer, ENV, served, b, nnb, fin)
                        }
                    })
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let install = |record: &v1::SpkiRotationRecord| {
            policy
                .install(
                    rotation_message(record).as_bytes(),
                    &record.origin_ed25519_sig,
                )
                .expect("verifiable")
        };
        let t0 = now_ms(&o.daemon);
        let hour = 3_600_000;

        let genesis = publish(a, None).await;
        let base = genesis.rotation_seq;
        assert_eq!(install(&genesis), base);
        assert_eq!(
            publish(a, None).await,
            genesis,
            "no re-sign before it is due"
        );

        let announced = publish(a, Some((t0 + hour, t0 + 2 * hour))).await;
        assert_eq!(install(&announced), base + 1);
        assert!(policy.accepts(&a, t0));
        assert!(!policy.accepts(&b, t0));
        assert!(policy.accepts(&b, t0 + hour));

        o.clock.advance(Duration::milliseconds(hour as i64));
        assert_eq!(
            publish(b, None).await,
            announced,
            "Switch (serving next) writes no record"
        );
        assert_eq!(
            publish(a, None).await,
            announced,
            "boot convergence in Switch is a no-op"
        );
        assert!(policy.accepts(&a, t0 + hour) && policy.accepts(&b, t0 + hour));

        o.clock.advance(Duration::milliseconds(hour as i64 - 1));
        assert_eq!(
            publish(b, None).await,
            announced,
            "no finalize before current_not_after"
        );
        o.clock.advance(Duration::milliseconds(1));
        let finalized = publish(b, None).await;
        assert_eq!(
            install(&finalized),
            base + 2,
            "Finalize at current_not_after is seq+2"
        );
        assert_eq!(finalized.current_spki, b.to_vec());
        assert!(finalized.next_spki.is_none());
        assert!(
            !policy.accepts(&a, t0 + 2 * hour),
            "finalize retires the old pin"
        );
        assert!(policy.accepts(&b, t0 + 2 * hour));

        o.clock
            .advance(Duration::milliseconds(ROTATION_RESIGN_MS as i64));
        let resigned = publish(b, None).await;
        assert_eq!(install(&resigned), base + 3);
        assert!(resigned.current_not_after_ms > finalized.current_not_after_ms);
    }

    type RotationStep = fn(
        &mut Tx,
        &SigningKey,
        [u8; 32],
        [u8; 32],
        u64,
    ) -> Result<v1::SpkiRotationRecord, Rejection>;

    #[tokio::test]
    async fn explicit_finalize_completes_an_announced_rotation_early() {
        let o = origin("finalize");
        let signer = SigningKey::from_bytes(&[9; 32]);
        let policy = RotationPolicy::new(ENV, signer.verifying_key().to_bytes());
        let (a, b) = ([0xA1; 32], [0xB2; 32]);
        let t0 = now_ms(&o.daemon);
        let run = |f: RotationStep| {
            let signer = signer.clone();
            o.daemon.host(move |tx| f(tx, &signer, a, b, t0))
        };
        let early = run(|tx, s, a, _, _| {
            current_rotation(tx, s, ENV, a).and_then(|_| finalize_rotation(tx, s, ENV, a))
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            early.code(),
            Some(IssueCode::InvalidArgument),
            "nothing announced to finalize"
        );
        let announced =
            run(|tx, s, a, b, t0| announce_rotation(tx, s, ENV, a, b, t0, t0 + 3_600_000))
                .await
                .unwrap()
                .unwrap();
        let finalized = run(|tx, s, _, b, _| finalize_rotation(tx, s, ENV, b))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finalized.rotation_seq, announced.rotation_seq + 1);
        assert_eq!(
            (
                finalized.current_spki.as_slice(),
                finalized.next_spki.as_ref()
            ),
            (b.as_slice(), None)
        );
        policy
            .install(
                rotation_message(&finalized).as_bytes(),
                &finalized.origin_ed25519_sig,
            )
            .unwrap();
        assert!(policy.accepts(&b, t0) && !policy.accepts(&a, t0));
    }

    #[tokio::test]
    async fn a_bad_device_cert_leaves_no_row() {
        let o = origin("bad-cert");
        let keys = o.daemon.mesh().host_keys().unwrap();
        let issuer = keys.ed25519.verifying_key().to_bytes();
        let admission = Admission::Device {
            grant: DeviceGrant {
                device_id: "tablet".into(),
                principal_id: "owner".into(),
                ed25519_pub: [1; 32],
                x25519_pub: [2; 32],
                scopes: ScopeSet::of(&[Scope::Read]),
                revoked: false,
            },
            label: String::new(),
            platform_key: String::new(),
        };
        let good = admission.cert(&keys.ed25519, ENV, 1);
        let widened = v1::DeviceCert {
            scopes: vec!["forward".into(), "read".into()],
            ..good.clone()
        };
        let foreign = admission.cert(&SigningKey::from_bytes(&[3; 32]), ENV, 1);
        let other_env = admission.cert(&keys.ed25519, "env-elsewhere", 1);
        for bad in [widened, foreign, other_env] {
            let refused = o
                .daemon
                .host(move |tx| admit_device(tx, &bad, &issuer, "", "", Some("verifier")))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(refused.code(), Some(IssueCode::PermissionDenied));
        }
        assert_eq!(
            scalar(&o.daemon, "SELECT COUNT(*) FROM device_keys").await,
            0
        );
        assert!(o.daemon.read(|s| s.internal.device_credentials.is_empty()));

        o.daemon
            .host(move |tx| admit_device(tx, &good, &issuer, "", "", None))
            .await
            .unwrap()
            .unwrap();
        let grant = o.daemon.mesh().device_grant("tablet").expect("row");
        assert_eq!(
            (grant.principal_id.as_str(), grant.ed25519_pub),
            ("owner", [1; 32])
        );
        assert_eq!(grant.scopes, ScopeSet::of(&[Scope::Read]));
    }

    fn qr_payload(qr: &v1::PairingQr) -> pake::QrPayload {
        let coordination = match (&qr.coordination_url, &qr.origin_node_pub, &qr.locator) {
            (Some(url), Some(node), Some(locator)) => Some(pake::QrCoordination {
                coordination_url: url.clone(),
                origin_node_pub: node.clone(),
                locator: locator.clone(),
            }),
            (None, None, None) => None,
            partial => panic!("Mode 2 QR fields are all-or-none: {partial:?}"),
        };
        pake::QrPayload {
            offer_id: qr.offer_id.clone(),
            origin_env_id: qr.origin_env_id.clone(),
            origin_ed25519_pub: key32(&qr.origin_ed25519_pub).unwrap(),
            origin_noise_x25519_pub: key32(&qr.origin_noise_x25519_pub).unwrap(),
            origin_sealing_x25519_pub: key32(&qr.origin_sealing_x25519_pub).unwrap(),
            tls_spki_sha256: key32(&qr.tls_spki_sha256).unwrap(),
            coordination,
            secret: Zeroizing::new(key32(&qr.secret).unwrap()),
        }
    }

    #[tokio::test]
    async fn qr_carries_mode2_addressing_all_or_none() {
        let o = origin("qr-mode2");
        let direct = offer(&o.daemon, JoinerKind::Device).await;
        let qr = direct.qr.unwrap();
        assert!(
            qr.coordination_url.is_none() && qr.origin_node_pub.is_none() && qr.locator.is_none()
        );
        assert!(direct.rendezvous_handle.is_none());
        let text = pake::format_qr_payload(&qr_payload(&qr)).unwrap();
        assert!(
            pake::parse_qr_payload(&text)
                .unwrap()
                .coordination
                .is_none()
        );

        o.daemon
            .mesh()
            .pairing()
            .set_coordination(Some(QrCoordination {
                coordination_url: "https://coord.example".into(),
                origin_node_pub: vec![7; 32],
            }));
        let mode2 = offer(&o.daemon, JoinerKind::Device).await;
        let locator = mode2.offer.as_ref().unwrap().locator.clone();
        let qr = mode2.qr.unwrap();
        assert_eq!(qr.locator.as_deref(), Some(locator.as_str()));
        assert_eq!(
            qr.coordination_url.as_deref(),
            Some("https://coord.example")
        );
        assert_eq!(qr.origin_node_pub.as_deref(), Some([7u8; 32].as_slice()));
        assert_eq!(
            mode2.rendezvous_handle,
            Some(canon::rendezvous_handle(&locator))
        );
        let payload = qr_payload(&qr);
        let parsed = pake::parse_qr_payload(&pake::format_qr_payload(&payload).unwrap()).unwrap();
        assert_eq!(parsed, payload);
        assert_eq!(parsed.coordination.unwrap().locator, locator);
    }

    async fn pair_join(
        o: &Origin,
        kind: JoinerKind,
        join: &v1::PairingJoin,
    ) -> Result<v1::PairingResult, Status> {
        let ctx = tls(4);
        let qr = offer(&o.daemon, kind).await.qr.unwrap();
        let pending = Joiner::over(&ctx, served(&o.daemon), kind)
            .start(&o.daemon, &ctx, &qr.offer_id, Code::Qr(&qr.secret), join)
            .await?;
        let keys = pending.keys.expect("cB");
        let response = pair_finish(&o.daemon, &ctx, pending.finish).await?;
        Ok(open_result(&keys, &response))
    }

    fn label_of(daemon: &AkortDaemon, device_id: &str) -> Option<String> {
        daemon.read(|s| {
            s.get::<v1::Device>(device_id)
                .map(|device| device.label.clone())
        })
    }

    #[tokio::test]
    async fn device_labels_are_stored_and_empty_ones_default_from_the_platform() {
        let o = origin("labels");
        pair_join(&o, JoinerKind::Device, &device_join("labelled", 1))
            .await
            .unwrap();
        assert_eq!(label_of(&o.daemon, "labelled").as_deref(), Some("Phone"));

        let mut unlabelled = device_join("unlabelled", 2);
        unlabelled.device.as_mut().unwrap().label = "  ".into();
        pair_join(&o, JoinerKind::Device, &unlabelled)
            .await
            .unwrap();
        assert_eq!(
            label_of(&o.daemon, "unlabelled").as_deref(),
            Some("ios device")
        );

        let mut bare = device_join("bare", 3);
        let device = bare.device.as_mut().unwrap();
        device.label.clear();
        device.platform_key.clear();
        pair_join(&o, JoinerKind::Device, &bare).await.unwrap();
        assert_eq!(label_of(&o.daemon, "bare").as_deref(), Some("device bare"));

        let mut sealed = device_join("sealed-device", 4);
        sealed.sealing_x25519_pub = vec![9; 32];
        let refused = pair_join(&o, JoinerKind::Device, &sealed)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(o.daemon.mesh().device_grant("sealed-device").is_none());
    }

    fn daemon_join(sealing: Vec<u8>) -> v1::PairingJoin {
        v1::PairingJoin {
            joiner_kind: Some(v1::PairingJoinerKind::Daemon as i32),
            daemon_env_id: Some("env-sealer".into()),
            ed25519_pub: SigningKey::from_bytes(&[7; 32])
                .verifying_key()
                .to_bytes()
                .to_vec(),
            noise_x25519_pub: vec![8; 32],
            sealing_x25519_pub: sealing,
            ..Default::default()
        }
    }

    async fn pinned_sealing(daemon: &Arc<AkortDaemon>) -> Option<Vec<u8>> {
        daemon
            .host(|tx| {
                tx.sql()
                    .query_row(
                        "SELECT sealing_x25519_pub FROM mesh_peer_pins WHERE env_id = 'env-sealer'",
                        [],
                        |row| row.get(0),
                    )
                    .map(Some)
                    .or_else(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        _ => Err(issue(IssueCode::Unsupported)),
                    })
            })
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn daemon_joiners_must_bring_a_sealing_key_which_is_pinned() {
        let o = origin("sealing");
        let refused = pair_join(&o, JoinerKind::Daemon, &daemon_join(Vec::new()))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert_eq!(pinned_sealing(&o.daemon).await, None);

        pair_join(&o, JoinerKind::Daemon, &daemon_join(vec![0x5E; 32]))
            .await
            .unwrap();
        assert_eq!(pinned_sealing(&o.daemon).await, Some(vec![0x5E; 32]));
    }

    #[tokio::test]
    async fn mode2_pairing_binds_the_tunnel_session_and_both_node_ids() {
        let o = origin("mode2");
        let spki = served(&o.daemon);
        let origin_path = PairPath::mode2("session-1", "joiner-node", "origin-node", spki);
        let mode2_start = |path: PairPath| {
            let daemon = o.daemon.clone();
            async move {
                let qr = offer(&daemon, JoinerKind::Device).await.qr.unwrap();
                let w =
                    pake::password_scalar(&qr.secret, &pake::pake_salt_qr(&qr.offer_id)).unwrap();
                let (spake, p_a) = Spake2::start(Role::Joiner, &w).unwrap();
                let started = pair_start_on(
                    &daemon,
                    path,
                    v1::PairStartRequest {
                        offer: Some(v1::pair_start_request::Offer::OfferId(qr.offer_id)),
                        p_a,
                    },
                )
                .await
                .unwrap();
                (spake, started)
            }
        };
        let joiner_view = |spake: Spake2, started: &v1::PairStartResponse, joiner: PairPath| {
            let context = started.context.as_ref().unwrap();
            let aad = pair_aad(context, &joiner.tls_spki_sha256, &joiner.path_binding).unwrap();
            spake
                .finish(
                    &pake::identity_a(JoinerKind::Device),
                    &pake::identity_b(&context.origin_env_id),
                    &started.p_b,
                    &aad,
                )
                .and_then(|keys| keys.verify_peer_confirmation(&started.c_b).map(|()| keys))
        };
        for wrong in [
            PairPath::mode2("session-2", "joiner-node", "origin-node", spki),
            PairPath::mode2("session-1", "other-joiner", "origin-node", spki),
        ] {
            let (spake, started) = mode2_start(origin_path).await;
            assert_eq!(
                joiner_view(spake, &started, wrong).err(),
                Some(PakeError::ConfirmationMismatch)
            );
        }

        o.clock
            .advance(Duration::milliseconds(LOCKOUT_WINDOW_MS as i64));
        let (spake, started) = mode2_start(origin_path).await;
        let keys = joiner_view(spake, &started, origin_path).expect("same session verifies cB");
        let finish = v1::PairFinishRequest {
            offer_id: started.context.as_ref().unwrap().offer_id.clone(),
            attempt_id: started.attempt_id.clone(),
            c_a: keys.confirm_mine.to_vec(),
            join_ciphertext: keys
                .take_sealer()
                .and_then(|sealer| sealer.seal(&device_join("tunnel-phone", 1).encode_to_vec()))
                .map(|sealed| sealed.into_bytes())
                .unwrap(),
        };
        let other_session = PairPath::mode2("session-2", "joiner-node", "origin-node", spki);
        let foreign = pair_finish_on(&o.daemon, other_session, finish.clone())
            .await
            .unwrap_err();
        assert_eq!(foreign.code(), tonic::Code::NotFound);
        let result = open_result(
            &keys,
            &pair_finish_on(&o.daemon, origin_path, finish)
                .await
                .unwrap(),
        );
        assert!(
            result.bearer.is_none(),
            "Mode 2 devices authenticate by static key, not bearer"
        );
        assert!(o.daemon.mesh().device_grant("tunnel-phone").is_some());
    }

    #[tokio::test]
    async fn rendezvous_sink_receives_offers_only_while_coordination_is_set() {
        let o = origin("rdv-sink");
        let (sink, mut published) = tokio::sync::mpsc::unbounded_channel::<RendezvousPublish>();
        let table = o.daemon.mesh().pairing();
        table.set_rendezvous_sink(Some(sink));
        offer(&o.daemon, JoinerKind::Device).await;
        assert!(
            published.try_recv().is_err(),
            "direct-only offers are not published"
        );
        table.set_coordination(Some(QrCoordination {
            coordination_url: "https://coord.example".into(),
            origin_node_pub: vec![3; 32],
        }));
        let publisher = tokio::spawn(async move {
            let (offer, reply) = published.recv().await.unwrap();
            reply.send(Ok(())).unwrap();
            (offer, published)
        });
        let minted = offer(&o.daemon, JoinerKind::Device).await;
        let (sent, mut published) = publisher.await.unwrap();
        assert_eq!(sent, minted, "create_offer returned only after the publish");
        table.set_rendezvous_sink(None);
        offer(&o.daemon, JoinerKind::Device).await;
        assert!(published.try_recv().is_err());
    }

    #[tokio::test]
    async fn abandon_burns_only_the_matching_live_attempt() {
        let o = origin("abandon");
        let minted = offer(&o.daemon, JoinerKind::Device).await;
        let offer_id = minted.offer.as_ref().unwrap().offer_id.clone();
        let w = pake::password_scalar(&minted.secret, &pake::pake_salt_qr(&offer_id)).unwrap();
        let (_spake, p_a) = Spake2::start(Role::Joiner, &w).unwrap();
        let started = pair_start_on(
            &o.daemon,
            PairPath::mode2("s", "joiner", "origin", served(&o.daemon)),
            v1::PairStartRequest {
                offer: Some(v1::pair_start_request::Offer::OfferId(offer_id.clone())),
                p_a,
            },
        )
        .await
        .unwrap();
        let table = o.daemon.mesh().pairing();
        table.abandon(&offer_id, "some-other-attempt");
        table.abandon("no-such-offer", &started.attempt_id);
        assert_eq!(table.offer_state(&offer_id), Some(OfferState::Started));
        table.abandon(&offer_id, &started.attempt_id);
        assert_eq!(table.offer_state(&offer_id), Some(OfferState::Burned));
        assert!(
            !table.is_locked_out(now_ms(&o.daemon)),
            "abandon is not a failed guess"
        );
    }
}
