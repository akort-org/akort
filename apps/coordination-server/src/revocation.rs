//! Signed operator revocation relay: verify, dedupe, store verbatim, serve back.
//!
//! Retention, eviction and replay are isolated per namespace and enrolled operator, so nobody else
//! can evict a genuine operator's envelopes or nonces.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;

use actix_web::{HttpRequest, HttpResponse, web};

use crate::error::ApiError;
use crate::metrics::Counter;
use crate::state::AppState;
use crate::wire::{
    self, NsRevocationListQuery, RevocationAccepted, RevocationEnvelope, RevocationListResponse,
    SignerEnrolled, SignerEnrollment,
};
use crate::{crypto, ratelimit, read_body};

pub const MAX_PER_SIGNER: usize = 256;
pub const MAX_REPLAY_PER_SIGNER: usize = 1024;
pub const MAX_SIGNERS_PER_NAMESPACE: usize = 16;
pub const MAX_NAMESPACES: usize = 10_000;
/// Each namespace may hold this many envelopes and this many replay records outside the shared
/// pools, so a flood in other namespaces can never starve an enrolled operator's first posts.
pub const NS_RESERVED_ENTRIES: usize = 8;
/// Envelopes and replay records above the per-namespace reservations, across all namespaces.
pub const MAX_NS_SHARED_ENTRIES: usize = 10_000;
pub const MAX_NS_SHARED_REPLAY: usize = 10_000;
/// An enrollment's signed `issued_at_ms` must be in `[now - ENROLL_MAX_AGE_MS, now +
/// ENROLL_MAX_SKEW_MS]`. Evicting a namespace forgets its high-water mark, so this window bounds
/// how long a captured enrollment can be replayed afterwards, in constant space. The window is
/// asymmetric because a future-dated enrollment would also pin the high-water mark ahead of every
/// honest enrollment, while a daemon's clock is only ever a little off.
pub const ENROLL_MAX_AGE_MS: u64 = 5 * 60 * 1000;
pub const ENROLL_MAX_SKEW_MS: u64 = 30 * 1000;
/// Live namespaces one source (IPv4 /32 or IPv6 /64) may have created. Namespaces are free to
/// mint, and one live envelope makes a namespace unevictable, so without this one client could pin
/// every slot.
pub const MAX_LIVE_NAMESPACES_PER_SOURCE: usize = 16;
/// Bounds the per-source table; it can only fill if every namespace slot is held.
pub const MAX_TRACKED_SOURCES: usize = MAX_NAMESPACES;
const MAX_BODY_BYTES: usize = 4 * 1024;
pub const REVOCATION_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const GLOBAL_SWEEP_INTERVAL_MS: u64 = 60_000;

#[derive(Debug)]
struct StoredRevocation {
    envelope: RevocationEnvelope,
    received_at_ms: u64,
}

fn expired(received_at_ms: u64, now_ms: u64) -> bool {
    received_at_ms.saturating_add(REVOCATION_TTL_MS) <= now_ms
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Totals {
    entries: usize,
    replay: usize,
}

impl Totals {
    fn add(&mut self, other: Totals) {
        self.entries += other.entries;
        self.replay += other.replay;
    }

    fn sub(&mut self, other: Totals) {
        self.entries = self.entries.saturating_sub(other.entries);
        self.replay = self.replay.saturating_sub(other.replay);
    }
}

/// Doubles a full queue exactly; `VecDeque`'s own growth never allocates fewer than four slots.
fn grow_exact<T>(queue: &mut VecDeque<T>) {
    if queue.len() == queue.capacity() {
        queue.reserve_exact(queue.len().max(1));
    }
}

/// Both queues are in arrival order, so expiry pops from the front; only `entries` is evicted by
/// count, while `replay` keeps every nonce for the full TTL (a superset of `entries`).
#[derive(Debug, Default)]
struct SignerLog {
    entries: VecDeque<StoredRevocation>,
    replay: VecDeque<(String, u64)>,
    nonces: HashMap<String, u64>,
}

impl SignerLog {
    fn sweep(&mut self, now_ms: u64) -> Totals {
        let mut removed = Totals::default();
        while self
            .entries
            .front()
            .is_some_and(|r| expired(r.received_at_ms, now_ms))
        {
            self.entries.pop_front();
            removed.entries += 1;
        }
        while self
            .replay
            .front()
            .is_some_and(|(_, at)| expired(*at, now_ms))
        {
            if let Some((nonce, _)) = self.replay.pop_front() {
                self.nonces.remove(&nonce);
                removed.replay += 1;
            }
        }
        if removed != Totals::default() {
            self.release_capacity();
        }
        removed
    }

    /// Records one envelope and its nonce, filed by `now_ms`, evicting the signer's oldest
    /// envelope to stay within [`MAX_PER_SIGNER`]. Both
    /// queues stay sorted by receipt time even if calls arrive out of order (clock steps), which
    /// the front-popping sweep relies on: an older record queued behind a newer one would
    /// otherwise outlive its expiry. The queues grow 1, 2, 4, ... instead of taking the four-slot
    /// minimum: signers are attacker-chosen, so tiny logs are the worst case.
    fn push(&mut self, envelope: RevocationEnvelope, now_ms: u64) {
        self.nonces.insert(envelope.nonce_b64.clone(), now_ms);
        grow_exact(&mut self.replay);
        let at = self.replay.partition_point(|(_, at)| *at <= now_ms);
        self.replay.insert(at, (envelope.nonce_b64.clone(), now_ms));
        let mut at = self.entries.partition_point(|r| r.received_at_ms <= now_ms);
        if self.entries.len() >= MAX_PER_SIGNER {
            if at == 0 {
                // Older than everything held, so it is the one a full log evicts.
                return;
            }
            self.entries.pop_front();
            at -= 1;
        }
        grow_exact(&mut self.entries);
        self.entries.insert(
            at,
            StoredRevocation {
                envelope,
                received_at_ms: now_ms,
            },
        );
    }

    /// Keeps capacity within twice the length: a log that was once full would otherwise keep its
    /// peak buffers for as long as one live nonce remains.
    fn release_capacity(&mut self) {
        fn shrink<T>(queue: &mut VecDeque<T>) {
            if queue.len() <= queue.capacity() / 2 {
                queue.shrink_to(queue.len());
            }
        }
        shrink(&mut self.entries);
        shrink(&mut self.replay);
        if self.nonces.len() <= self.nonces.capacity() / 2 {
            self.nonces.shrink_to(self.nonces.len());
        }
    }
}

/// Who created a namespace: the client's IPv4 /32 or IPv6 /64, as resolved by the rate limiter.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceKey(u128);

impl SourceKey {
    pub fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(v4) => Self(u128::from(u32::from(v4))),
            IpAddr::V6(v6) => Self((1 << 64) | (u128::from(v6) >> 64)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_live_namespaces_per_source: usize,
    pub max_tracked_sources: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_live_namespaces_per_source: MAX_LIVE_NAMESPACES_PER_SOURCE,
            max_tracked_sources: MAX_TRACKED_SOURCES,
        }
    }
}

/// A failure: a plain [`ApiError`], or the per-source quota, which has no `ApiError` code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NsError {
    Api(ApiError),
    /// 429 `namespace_quota`: the creating source already holds its share of live namespaces.
    NamespaceQuota,
}

impl From<ApiError> for NsError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl std::fmt::Display for NsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(err) => err.fmt(f),
            Self::NamespaceQuota => f.write_str("namespace_quota"),
        }
    }
}

impl actix_web::ResponseError for NsError {
    fn status_code(&self) -> actix_web::http::StatusCode {
        match self {
            Self::Api(err) => err.status_code(),
            Self::NamespaceQuota => actix_web::http::StatusCode::TOO_MANY_REQUESTS,
        }
    }

    fn error_response(&self) -> HttpResponse {
        match self {
            Self::Api(err) => err.error_response(),
            Self::NamespaceQuota => HttpResponse::TooManyRequests().json(wire::ErrorBody {
                error: "namespace_quota".to_owned(),
            }),
        }
    }
}

/// Live-namespace counts per source; a source with none has no row.
type Sources = HashMap<SourceKey, usize>;

fn acquire_slot(sources: &mut Sources, limits: Limits, source: SourceKey) -> Result<(), NsError> {
    let held = sources.get(&source).copied().unwrap_or(0);
    if held >= limits.max_live_namespaces_per_source {
        return Err(NsError::NamespaceQuota);
    }
    if held == 0 && sources.len() >= limits.max_tracked_sources {
        return Err(ApiError::Capacity.into());
    }
    *sources.entry(source).or_default() += 1;
    Ok(())
}

fn release_slot(sources: &mut Sources, space: &mut Namespace) {
    if !std::mem::take(&mut space.holds_slot) {
        return;
    }
    if let Some(held) = sources.get_mut(&space.source) {
        *held -= 1;
        if *held == 0 {
            sources.remove(&space.source);
        }
    }
}

/// One namespace. Only operators enrolled by the namespace's `env_pub` may post into it.
#[derive(Debug, Default)]
struct Namespace {
    /// The source that enrolled this namespace. It is charged one quota slot (`holds_slot`) only
    /// while the namespace holds a live envelope.
    source: SourceKey,
    holds_slot: bool,
    operators: HashSet<String>,
    /// Highest accepted enrollment `issued_at_ms`: a constant-space replay guard.
    enroll_high_water_ms: u64,
    signers: HashMap<String, SignerLog>,
    usage: Totals,
    /// Last successful enroll or post; orders eviction.
    last_active_ms: u64,
    /// The `last_active_ms` this namespace is filed under in `NsInner::idle`, if it is.
    idle_at: Option<u64>,
    /// Receipt time of its oldest replay record, as filed in `NsInner::expiry`, if it has any.
    expiry_at: Option<u64>,
}

/// The part of a namespace's usage that counts against the shared pools.
fn above_reservation(usage: Totals) -> Totals {
    Totals {
        entries: usage.entries.saturating_sub(NS_RESERVED_ENTRIES),
        replay: usage.replay.saturating_sub(NS_RESERVED_ENTRIES),
    }
}

/// Keeps `idle` holding exactly the namespaces without envelopes, filed by last activity.
fn reindex(idle: &mut BTreeSet<(u64, String)>, ns: &str, space: &mut Namespace) {
    let want_idle = space.usage.entries == 0;
    if space.idle_at.is_none() && !want_idle {
        return;
    }
    if let Some(at) = space.idle_at.take() {
        idle.remove(&(at, ns.to_owned()));
    }
    if want_idle {
        idle.insert((space.last_active_ms, ns.to_owned()));
        space.idle_at = Some(space.last_active_ms);
    }
}

/// Keeps `expiry` holding each namespace once, filed by when its oldest record becomes due.
fn refile_expiry(expiry: &mut BTreeSet<(u64, String)>, ns: &str, space: &mut Namespace) {
    let next = space
        .signers
        .values()
        .filter_map(|log| log.replay.front())
        .map(|(_, at)| *at)
        .min();
    if next == space.expiry_at {
        return;
    }
    if let Some(at) = space.expiry_at.take() {
        expiry.remove(&(at, ns.to_owned()));
    }
    if let Some(at) = next {
        expiry.insert((at, ns.to_owned()));
        space.expiry_at = Some(at);
    }
}

impl Namespace {
    fn sweep(&mut self, now_ms: u64) -> Totals {
        let mut removed = Totals::default();
        self.signers.retain(|_, log| {
            removed.add(log.sweep(now_ms));
            !log.replay.is_empty()
        });
        removed
    }
}

/// Per-`ns` storage, replay and caps.
#[derive(Debug, Default)]
struct NsInner {
    by_ns: HashMap<String, Namespace>,
    /// Usage above each namespace's reservation, the only part the shared pools bound.
    shared: Totals,
    /// Namespaces holding no envelopes, oldest activity first: the eviction candidates.
    idle: BTreeSet<(u64, String)>,
    sources: Sources,
    /// Every namespace holding records, by when its oldest one expires.
    expiry: BTreeSet<(u64, String)>,
    last_global_sweep_ms: u64,
}

impl NsInner {
    /// Reaps every expired record before the caller decides anything. The expiry index makes this
    /// exact and cheap (only due namespaces are touched), so quota, pool and eviction decisions
    /// never see counts that merely lag a periodic sweep.
    fn sweep(&mut self, now_ms: u64) {
        while let Some((at, ns)) = self
            .expiry
            .first()
            .filter(|(at, _)| expired(*at, now_ms))
            .cloned()
        {
            self.sweep_one(&ns, now_ms);
            // Already refiled under a later time; this only stops a stuck entry from looping.
            self.expiry.remove(&(at, ns));
        }
        if now_ms.saturating_sub(self.last_global_sweep_ms) >= GLOBAL_SWEEP_INTERVAL_MS {
            self.last_global_sweep_ms = now_ms;
            if self.by_ns.len() < self.by_ns.capacity() / 4 {
                self.by_ns.shrink_to(self.by_ns.len());
            }
        }
    }

    fn sweep_one(&mut self, ns: &str, now_ms: u64) {
        let Self {
            by_ns,
            shared,
            idle,
            sources,
            expiry,
            ..
        } = self;
        let Some(space) = by_ns.get_mut(ns) else {
            return;
        };
        let removed = space.sweep(now_ms);
        if removed == Totals::default() {
            return;
        }
        shared.sub(above_reservation(space.usage));
        space.usage.sub(removed);
        shared.add(above_reservation(space.usage));
        if space.usage.entries == 0 {
            release_slot(sources, space);
        }
        reindex(idle, ns, space);
        refile_expiry(expiry, ns, space);
    }

    /// Drops the least-recently-active namespace without envelopes; false when there is none.
    fn evict_idle(&mut self) -> bool {
        let Some((_, victim)) = self.idle.pop_first() else {
            return false;
        };
        if let Some(mut space) = self.by_ns.remove(&victim) {
            self.shared.sub(above_reservation(space.usage));
            release_slot(&mut self.sources, &mut space);
            if let Some(at) = space.expiry_at {
                self.expiry.remove(&(at, victim));
            }
        }
        true
    }
}

#[derive(Debug, Default)]
pub struct RevocationStore {
    ns: Mutex<NsInner>,
    limits: Limits,
}

impl RevocationStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// `AppState` builds the store with [`Limits::default`]: `Config` has no hook for these yet.
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    pub fn responsive(&self) -> bool {
        crate::state::lock_healthy(&self.ns)
    }

    fn lock_ns(&self) -> std::sync::MutexGuard<'_, NsInner> {
        self.ns.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Enrolls `operator_pub_b64` into a signature-verified `ns`, created by `source`.
    /// `issued_at_ms` must be in `[now - ENROLL_MAX_AGE_MS, now + ENROLL_MAX_SKEW_MS]` and exceed
    /// every enrollment the namespace has accepted, so a captured enrollment cannot be replayed
    /// (409 `stale_enrollment`) in constant space, even after the namespace was evicted. Every
    /// rejection happens before any state is created. An enrollment never charges `source`'s
    /// quota (only a live envelope does, see [`insert_ns`](Self::insert_ns)), so abandoned
    /// enrollments cannot lock a source out; the namespace is an idle slot until its first post.
    /// At the namespace cap the least-recently-active namespace without envelopes makes room, and
    /// only when every namespace holds envelopes is the answer 503 `capacity`. `source` is
    /// remembered as the namespace's creator for that later charge.
    pub fn enroll(
        &self,
        source: SourceKey,
        ns: &str,
        operator_pub_b64: &str,
        issued_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), NsError> {
        if issued_at_ms.saturating_add(ENROLL_MAX_AGE_MS) < now_ms
            || issued_at_ms > now_ms.saturating_add(ENROLL_MAX_SKEW_MS)
        {
            return Err(ApiError::Conflict("stale_enrollment").into());
        }
        let mut inner = self.lock_ns();
        inner.sweep(now_ms);
        let NsInner { by_ns, idle, .. } = &mut *inner;
        if let Some(space) = by_ns.get_mut(ns) {
            if issued_at_ms <= space.enroll_high_water_ms {
                return Err(ApiError::Conflict("stale_enrollment").into());
            }
            if !space.operators.contains(operator_pub_b64)
                && space.operators.len() >= MAX_SIGNERS_PER_NAMESPACE
            {
                return Err(ApiError::Capacity.into());
            }
            space.enroll_high_water_ms = issued_at_ms;
            space.operators.insert(operator_pub_b64.to_owned());
            space.last_active_ms = now_ms;
            reindex(idle, ns, space);
            return Ok(());
        }
        if by_ns.len() >= MAX_NAMESPACES && !inner.evict_idle() {
            return Err(ApiError::Capacity.into());
        }
        let mut space = Namespace {
            source,
            operators: HashSet::from([operator_pub_b64.to_owned()]),
            enroll_high_water_ms: issued_at_ms,
            last_active_ms: now_ms,
            ..Namespace::default()
        };
        reindex(&mut inner.idle, ns, &mut space);
        inner.by_ns.insert(ns.to_owned(), space);
        Ok(())
    }

    /// Stores a signature-verified envelope from an enrolled operator of `ns`. A namespace's
    /// first [`NS_RESERVED_ENTRIES`] envelopes and replay records never count against the shared
    /// pools, so other namespaces cannot lock an enrolled operator out. A namespace holding no
    /// envelope is not charged to its creating source; its first post charges one slot, or gets
    /// [`NsError::NamespaceQuota`] when the source already holds its share. The check, the charge
    /// and the insert happen under one lock with nothing failable in between, so concurrent first
    /// posts cannot overshoot the quota.
    pub fn insert_ns(
        &self,
        ns: &str,
        envelope: RevocationEnvelope,
        now_ms: u64,
    ) -> Result<(), NsError> {
        self.insert_ns_now(ns, envelope, || now_ms)
    }

    /// [`insert_ns`](Self::insert_ns) reading the clock inside the critical section, so
    /// concurrent posts are stamped in the order they are stored.
    pub fn insert_ns_now(
        &self,
        ns: &str,
        envelope: RevocationEnvelope,
        now: impl FnOnce() -> u64,
    ) -> Result<(), NsError> {
        let mut inner = self.lock_ns();
        let now_ms = now();
        inner.sweep(now_ms);
        let NsInner {
            by_ns,
            shared,
            idle,
            sources,
            expiry,
            ..
        } = &mut *inner;
        let space = by_ns
            .get_mut(ns)
            .filter(|space| space.operators.contains(&envelope.operator_pub_b64))
            .ok_or(ApiError::Forbidden("signer_not_enrolled"))?;
        let known = space.signers.get(&envelope.operator_pub_b64);
        if known.is_some_and(|log| log.nonces.contains_key(&envelope.nonce_b64)) {
            return Err(ApiError::Conflict("replay").into());
        }
        if known.is_some_and(|log| log.replay.len() >= MAX_REPLAY_PER_SIGNER) {
            return Err(ApiError::Capacity.into());
        }
        let evicts = known.is_some_and(|log| log.entries.len() >= MAX_PER_SIGNER);
        let added = Totals {
            entries: usize::from(!evicts),
            replay: 1,
        };
        let mut usage = space.usage;
        usage.add(added);
        let (before, after) = (above_reservation(space.usage), above_reservation(usage));
        if shared.entries + after.entries - before.entries > MAX_NS_SHARED_ENTRIES
            || shared.replay + after.replay - before.replay > MAX_NS_SHARED_REPLAY
        {
            return Err(ApiError::Capacity.into());
        }
        if !space.holds_slot {
            acquire_slot(sources, self.limits, space.source)?;
            space.holds_slot = true;
        }
        space
            .signers
            .entry(envelope.operator_pub_b64.clone())
            .or_default()
            .push(envelope, now_ms);
        space.usage = usage;
        space.last_active_ms = now_ms;
        shared.sub(before);
        shared.add(after);
        reindex(idle, ns, space);
        refile_expiry(expiry, ns, space);
        Ok(())
    }

    /// Envelopes of `ns` with `issued_at_ms >= since_ms`, ascending. An unknown `ns` is 403 so a
    /// daemon re-enrolls after a relay restart.
    pub fn list_ns(
        &self,
        ns: &str,
        since_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<Vec<RevocationEnvelope>, ApiError> {
        let mut inner = self.lock_ns();
        inner.sweep(now_ms);
        let space = inner
            .by_ns
            .get(ns)
            .ok_or(ApiError::Forbidden("signer_not_enrolled"))?;
        let since = since_ms.unwrap_or(0);
        let mut out: Vec<RevocationEnvelope> = space
            .signers
            .values()
            .flat_map(|log| log.entries.iter().map(|r| &r.envelope))
            .filter(|e| e.issued_at_ms >= since)
            .cloned()
            .collect();
        out.sort_by_key(|e| e.issued_at_ms);
        Ok(out)
    }

    pub fn namespace_count(&self) -> usize {
        self.lock_ns().by_ns.len()
    }

    /// Unexpired envelopes per `environment_id`, summed across namespaces.
    pub fn counts_by_environment(&self, now_ms: u64) -> BTreeMap<String, usize> {
        let inner = self.lock_ns();
        let mut counts = BTreeMap::new();
        let live = inner
            .by_ns
            .values()
            .flat_map(|space| space.signers.values())
            .flat_map(|log| &log.entries)
            .filter(|r| !expired(r.received_at_ms, now_ms));
        for stored in live {
            *counts
                .entry(stored.envelope.environment_id.clone())
                .or_default() += 1;
        }
        counts
    }
}

fn namespace_path(ns: web::Path<String>) -> Result<String, ApiError> {
    let ns = ns.into_inner();
    if !wire::is_valid_namespace(&ns) {
        return Err(ApiError::Validation("invalid_namespace"));
    }
    Ok(ns)
}

/// `POST /v2/ns/{ns}/signers` → 200 `SignerEnrolled`. Requires `SHA-256(env_pub) == ns` and an
/// `env_pub` signature over the enroll-v2 string, so nobody can squat another namespace.
pub async fn enroll_v2(
    state: web::Data<AppState>,
    req: HttpRequest,
    ns: web::Path<String>,
    payload: web::Payload,
) -> Result<HttpResponse, NsError> {
    let source = SourceKey::of(ratelimit::admit(&state, &req)?);
    let ns = namespace_path(ns)?;
    let body = read_body(payload, MAX_BODY_BYTES).await?;
    let enrollment: SignerEnrollment = wire::parse_json(&body)?;
    enrollment.validate()?;
    crypto::decode_public_key(&enrollment.operator_pub_b64)
        .map_err(|_| ApiError::Validation("invalid_operator_pub"))?;
    let env_pub = crypto::decode_public_key(&enrollment.env_pub_b64).map_err(ApiError::from)?;
    if !crypto::constant_time_eq(
        crypto::namespace_of(env_pub.as_bytes()).as_bytes(),
        ns.as_bytes(),
    ) {
        return Err(ApiError::Forbidden("namespace_mismatch").into());
    }
    let message = crypto::enroll_message_v2(
        &ns,
        &enrollment.operator_pub_b64,
        enrollment.issued_at_ms,
        &enrollment.nonce_b64,
    );
    crypto::verify_ed25519(
        &enrollment.env_pub_b64,
        message.as_bytes(),
        &enrollment.sig_b64,
    )
    .map_err(|_| ApiError::BadSignature)?;
    state.revocations.enroll(
        source,
        &ns,
        &enrollment.operator_pub_b64,
        enrollment.issued_at_ms,
        state.now_ms(),
    )?;
    Ok(HttpResponse::Ok().json(SignerEnrolled { enrolled: true }))
}

/// `POST /v2/ns/{ns}/revocations` → 202. The signature binds `ns`; unenrolled operators get 403.
pub async fn post_v2(
    state: web::Data<AppState>,
    req: HttpRequest,
    ns: web::Path<String>,
    payload: web::Payload,
) -> Result<HttpResponse, NsError> {
    ratelimit::admit(&state, &req)?;
    let ns = namespace_path(ns)?;
    let body = read_body(payload, MAX_BODY_BYTES).await?;
    let envelope: RevocationEnvelope = wire::parse_json(&body)?;
    envelope.validate()?;
    let message = crypto::revocation_message_v2(
        &ns,
        &envelope.environment_id,
        &envelope.device_id,
        envelope.issued_at_ms,
        &envelope.nonce_b64,
    );
    crypto::verify_ed25519(
        &envelope.operator_pub_b64,
        message.as_bytes(),
        &envelope.signature_b64,
    )
    .map_err(|_| ApiError::BadSignature)?;
    state
        .revocations
        .insert_ns_now(&ns, envelope, || state.now_ms())?;
    state.metrics.inc(Counter::Revocations);
    Ok(HttpResponse::Accepted().json(RevocationAccepted { accepted: true }))
}

/// `GET /v2/ns/{ns}/revocations?since_ms=` → 200 `RevocationListResponse`.
pub async fn list_v2(
    state: web::Data<AppState>,
    req: HttpRequest,
    ns: web::Path<String>,
) -> Result<HttpResponse, ApiError> {
    ratelimit::admit(&state, &req)?;
    let ns = namespace_path(ns)?;
    let query = NsRevocationListQuery::parse(req.query_string())?;
    let revocations = state
        .revocations
        .list_ns(&ns, query.since_ms, state.now_ms())?;
    Ok(HttpResponse::Ok().json(RevocationListResponse { revocations }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_app;
    use crate::config::Config;
    use crate::testing::{TEST_START_MS, TestHarness, harness};
    use actix_web::http::StatusCode;
    use actix_web::test;
    use ed25519_dalek::{Signer, SigningKey};

    fn nonce(i: usize) -> String {
        crypto::b64_encode(&(i as u64).to_be_bytes())
    }

    async fn get_list(h: &TestHarness, uri: &str) -> (StatusCode, serde_json::Value) {
        let app = test::init_service(build_app(h.state.clone())).await;
        let resp = test::call_service(&app, test::TestRequest::get().uri(uri).to_request()).await;
        let status = resp.status();
        (status, test::read_body_json(resp).await)
    }

    fn raw(env: &str, operator: &str, i: usize) -> RevocationEnvelope {
        RevocationEnvelope {
            environment_id: env.into(),
            device_id: "dev".into(),
            operator_pub_b64: operator.into(),
            issued_at_ms: i as u64,
            nonce_b64: nonce(i),
            signature_b64: String::new(),
        }
    }

    mod v2 {
        use super::*;

        fn ns_of(env: &SigningKey) -> String {
            crypto::namespace_of(env.verifying_key().as_bytes())
        }

        fn pub_b64(sk: &SigningKey) -> String {
            crypto::b64_encode(sk.verifying_key().as_bytes())
        }

        fn enrollment(
            env: &SigningKey,
            ns: &str,
            operator: &SigningKey,
            n: usize,
        ) -> SignerEnrollment {
            enrollment_at(env, ns, operator, TEST_START_MS + n as u64, n)
        }

        fn enrollment_at(
            env: &SigningKey,
            ns: &str,
            operator: &SigningKey,
            issued_at_ms: u64,
            n: usize,
        ) -> SignerEnrollment {
            let msg = crypto::enroll_message_v2(ns, &pub_b64(operator), issued_at_ms, &nonce(n));
            SignerEnrollment {
                env_pub_b64: pub_b64(env),
                operator_pub_b64: pub_b64(operator),
                issued_at_ms,
                nonce_b64: nonce(n),
                sig_b64: crypto::b64_encode(&env.sign(msg.as_bytes()).to_bytes()),
            }
        }

        fn signed_v2(
            op: &SigningKey,
            ns: &str,
            env_id: &str,
            device: &str,
            n: usize,
        ) -> RevocationEnvelope {
            let msg = crypto::revocation_message_v2(ns, env_id, device, 10, &nonce(n));
            RevocationEnvelope {
                environment_id: env_id.into(),
                device_id: device.into(),
                operator_pub_b64: pub_b64(op),
                issued_at_ms: 10,
                nonce_b64: nonce(n),
                signature_b64: crypto::b64_encode(&op.sign(msg.as_bytes()).to_bytes()),
            }
        }

        async fn post<T: serde::Serialize>(
            h: &TestHarness,
            uri: &str,
            body: &T,
        ) -> (StatusCode, serde_json::Value) {
            let app = test::init_service(build_app(h.state.clone())).await;
            let req = test::TestRequest::post()
                .uri(uri)
                .set_json(body)
                .to_request();
            let resp = test::call_service(&app, req).await;
            let status = resp.status();
            (status, test::read_body_json(resp).await)
        }

        fn keys() -> (SigningKey, SigningKey) {
            (
                SigningKey::from_bytes(&[1; 32]),
                SigningKey::from_bytes(&[2; 32]),
            )
        }

        #[actix_web::test]
        async fn enrolled_operator_posts_and_daemon_lists() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let ns = ns_of(&env);
            let (status, body) = post(
                &h,
                &format!("/v2/ns/{ns}/signers"),
                &enrollment(&env, &ns, &op, 1),
            )
            .await;
            assert_eq!(
                (status, body),
                (StatusCode::OK, serde_json::json!({"enrolled": true}))
            );
            let envelope = signed_v2(&op, &ns, "env-a", "dev-1", 2);
            let (status, _) = post(&h, &format!("/v2/ns/{ns}/revocations"), &envelope).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let (status, body) =
                get_list(&h, &format!("/v2/ns/{ns}/revocations?since_ms=10")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, serde_json::json!({"revocations": [envelope]}));
            let same_nonce = signed_v2(&op, &ns, "env-a", "dev-2", 2);
            for replay in [&envelope, &same_nonce] {
                let (status, body) = post(&h, &format!("/v2/ns/{ns}/revocations"), replay).await;
                assert_eq!(
                    (status, body),
                    (StatusCode::CONFLICT, serde_json::json!({"error": "replay"}))
                );
            }
            assert_eq!(h.state.metrics.get(Counter::Revocations), 1);
        }

        #[actix_web::test]
        async fn unenrolled_signer_and_unknown_namespace_get_403() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let ns = ns_of(&env);
            let envelope = signed_v2(&op, &ns, "env-a", "dev-1", 1);
            let (status, body) = post(&h, &format!("/v2/ns/{ns}/revocations"), &envelope).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "signer_not_enrolled");
            let (status, body) = get_list(&h, &format!("/v2/ns/{ns}/revocations")).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::FORBIDDEN, Some("signer_not_enrolled"))
            );

            let stranger = SigningKey::from_bytes(&[3; 32]);
            post(
                &h,
                &format!("/v2/ns/{ns}/signers"),
                &enrollment(&env, &ns, &op, 2),
            )
            .await;
            let foreign = signed_v2(&stranger, &ns, "env-a", "dev-1", 3);
            let (status, _) = post(&h, &format!("/v2/ns/{ns}/revocations"), &foreign).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        #[actix_web::test]
        async fn namespace_cannot_be_squatted_or_forged() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let ns = ns_of(&env);
            let attacker = SigningKey::from_bytes(&[4; 32]);
            let squat = enrollment(&attacker, &ns, &attacker, 1);
            let (status, body) = post(&h, &format!("/v2/ns/{ns}/signers"), &squat).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::FORBIDDEN, Some("namespace_mismatch"))
            );
            let mut forged = enrollment(&env, &ns, &op, 2);
            forged.operator_pub_b64 = pub_b64(&attacker);
            let (status, body) = post(&h, &format!("/v2/ns/{ns}/signers"), &forged).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::BAD_REQUEST, Some("bad_signature"))
            );
            let (status, _) =
                post(&h, "/v2/ns/not-hex/signers", &enrollment(&env, &ns, &op, 3)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        #[actix_web::test]
        async fn same_environment_id_is_isolated_per_namespace() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let ns = ns_of(&env);
            let attacker = SigningKey::from_bytes(&[4; 32]);
            let ns_b = ns_of(&attacker);
            post(
                &h,
                &format!("/v2/ns/{ns}/signers"),
                &enrollment(&env, &ns, &op, 1),
            )
            .await;
            post(
                &h,
                &format!("/v2/ns/{ns_b}/signers"),
                &enrollment(&attacker, &ns_b, &attacker, 1),
            )
            .await;

            let hostile = signed_v2(&attacker, &ns_b, "env-a", "dev-1", 2);
            let (status, _) = post(&h, &format!("/v2/ns/{ns_b}/revocations"), &hostile).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let (status, _) = post(&h, &format!("/v2/ns/{ns}/revocations"), &hostile).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "ns-bound signature fails elsewhere"
            );
            let genuine = signed_v2(&op, &ns, "env-a", "dev-1", 3);
            let (status, _) = post(&h, &format!("/v2/ns/{ns_b}/revocations"), &genuine).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "cannot be replayed into another ns"
            );

            let (_, body) = get_list(&h, &format!("/v2/ns/{ns}/revocations")).await;
            assert_eq!(body, serde_json::json!({"revocations": []}));
        }

        #[actix_web::test]
        async fn replayed_older_enrollment_is_stale() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let other = SigningKey::from_bytes(&[5; 32]);
            let ns = ns_of(&env);
            let uri = format!("/v2/ns/{ns}/signers");
            let old = enrollment(&env, &ns, &op, 1);
            assert_eq!(post(&h, &uri, &old).await.0, StatusCode::OK);
            assert_eq!(
                post(&h, &uri, &enrollment(&env, &ns, &other, 2)).await.0,
                StatusCode::OK
            );
            let (status, body) = post(&h, &uri, &old).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"], "stale_enrollment");
            assert_eq!(
                post(&h, &uri, &enrollment(&env, &ns, &op, 3)).await.0,
                StatusCode::OK
            );
            assert_eq!(h.state.revocations.namespace_count(), 1);
        }

        const NOW: u64 = TEST_START_MS;

        fn src_n(n: u8) -> SourceKey {
            SourceKey::of(IpAddr::from([10, 0, 0, n]))
        }

        fn src() -> SourceKey {
            src_n(1)
        }

        /// No per-source quota, for tests that need thousands of namespaces from one source.
        fn open_store() -> RevocationStore {
            RevocationStore::with_limits(Limits {
                max_live_namespaces_per_source: usize::MAX,
                ..Limits::default()
            })
        }

        fn ns_n(i: usize) -> String {
            format!("{i:064x}")
        }

        /// `count` namespaces enrolled one millisecond apart, so index order is activity order.
        fn enroll_idle(store: &RevocationStore, count: usize) {
            for i in 0..count {
                let at = NOW + i as u64;
                store.enroll(src(), &ns_n(i), "op", at, at).unwrap();
            }
        }

        fn idle_len(store: &RevocationStore) -> usize {
            store.lock_ns().idle.len()
        }

        #[::core::prelude::v1::test]
        fn operator_count_is_bounded_per_namespace() {
            let ns = "a".repeat(64);
            let store = open_store();
            for i in 0..MAX_SIGNERS_PER_NAMESPACE {
                store
                    .enroll(src(), &ns, &format!("op{i}"), NOW + i as u64 + 1, NOW)
                    .unwrap();
            }
            assert_eq!(
                store.enroll(src(), &ns, "op-new", NOW + 100, NOW),
                Err(ApiError::Capacity.into())
            );
            store.enroll(src(), &ns, "op0", NOW + 101, NOW).unwrap();
        }

        #[::core::prelude::v1::test]
        fn idle_namespaces_never_block_a_new_origin() {
            let store = open_store();
            enroll_idle(&store, MAX_NAMESPACES);
            assert_eq!(idle_len(&store), MAX_NAMESPACES);

            // Re-enrolling the oldest namespace makes it the most recently active.
            let later = NOW + MAX_NAMESPACES as u64;
            store.enroll(src(), &ns_n(0), "op", later, later).unwrap();
            store
                .enroll(src(), "f".repeat(64).as_str(), "op", later + 1, later + 1)
                .unwrap();
            assert_eq!(store.namespace_count(), MAX_NAMESPACES);
            assert_eq!(idle_len(&store), MAX_NAMESPACES);
            assert!(store.list_ns(&ns_n(0), None, later + 2).is_ok());
            assert_eq!(
                store.list_ns(&ns_n(1), None, later + 2),
                Err(ApiError::Forbidden("signer_not_enrolled")),
                "the least recently active idle namespace is the one evicted"
            );
        }

        #[::core::prelude::v1::test]
        fn namespaces_with_live_envelopes_are_never_evicted() {
            let store = open_store();
            for i in 0..MAX_NAMESPACES {
                store.enroll(src(), &ns_n(i), "op", NOW + 1, NOW).unwrap();
                store.insert_ns(&ns_n(i), raw("e", "op", i), NOW).unwrap();
            }
            assert_eq!(idle_len(&store), 0);
            let newcomer = "f".repeat(64);
            assert_eq!(
                store.enroll(src(), &newcomer, "op", NOW + 1, NOW),
                Err(ApiError::Capacity.into())
            );
            assert_eq!(store.namespace_count(), MAX_NAMESPACES);
            assert_eq!(
                store.list_ns(&newcomer, None, NOW),
                Err(ApiError::Forbidden("signer_not_enrolled")),
                "a refused enrollment creates nothing"
            );
            assert_eq!(store.list_ns(&ns_n(0), None, NOW).unwrap().len(), 1);

            let expired = NOW + REVOCATION_TTL_MS + GLOBAL_SWEEP_INTERVAL_MS;
            store
                .enroll(src(), &newcomer, "op", expired, expired)
                .unwrap();
            assert_eq!(store.namespace_count(), MAX_NAMESPACES);
            assert_eq!(idle_len(&store), MAX_NAMESPACES);
        }

        #[::core::prelude::v1::test]
        fn rejected_enrollment_creates_no_namespace() {
            let store = open_store();
            let ns = ns_n(1);
            for bad in [
                0,
                1,
                NOW - ENROLL_MAX_AGE_MS - 1,
                NOW + ENROLL_MAX_SKEW_MS + 1,
                NOW + ENROLL_MAX_AGE_MS,
                u64::MAX,
            ] {
                assert_eq!(
                    store.enroll(src(), &ns, "op", bad, NOW),
                    Err(ApiError::Conflict("stale_enrollment").into()),
                    "{bad}"
                );
            }
            assert_eq!(store.namespace_count(), 0);
            assert_eq!(idle_len(&store), 0);
            assert_eq!(
                store.list_ns(&ns, None, NOW),
                Err(ApiError::Forbidden("signer_not_enrolled"))
            );
            store
                .enroll(src(), &ns, "op", NOW - ENROLL_MAX_AGE_MS, NOW)
                .unwrap();
            store
                .enroll(src(), &ns_n(2), "op", NOW + ENROLL_MAX_SKEW_MS, NOW)
                .unwrap();
        }

        /// Source `n` creates `count` namespaces numbered from `first`, each with one live envelope.
        fn create_live(store: &RevocationStore, source: SourceKey, first: usize, count: usize) {
            for i in first..first + count {
                store
                    .enroll(source, &ns_n(i), "op", NOW + 1, NOW)
                    .unwrap_or_else(|e| panic!("enroll {i}: {e:?}"));
                store.insert_ns(&ns_n(i), raw("e", "op", i), NOW).unwrap();
            }
        }

        fn held_by(store: &RevocationStore, source: SourceKey) -> usize {
            store.lock_ns().sources.get(&source).copied().unwrap_or(0)
        }

        #[::core::prelude::v1::test]
        fn abandoned_enrollments_never_charge_the_quota() {
            let store = RevocationStore::new();
            for i in 0..=MAX_LIVE_NAMESPACES_PER_SOURCE {
                store.enroll(src(), &ns_n(i), "op", NOW + 1, NOW).unwrap();
            }
            assert_eq!(held_by(&store, src()), 0);
            assert_eq!(idle_len(&store), MAX_LIVE_NAMESPACES_PER_SOURCE + 1);

            let origin = ns_n(100);
            store.enroll(src(), &origin, "op", NOW + 1, NOW).unwrap();
            store.insert_ns(&origin, raw("e", "op", 0), NOW).unwrap();
            assert_eq!(held_by(&store, src()), 1);
            assert_eq!(store.list_ns(&origin, None, NOW).unwrap().len(), 1);
        }

        #[::core::prelude::v1::test]
        fn a_source_cannot_pin_more_live_namespaces_than_its_quota() {
            let store = RevocationStore::new();
            create_live(&store, src(), 0, MAX_LIVE_NAMESPACES_PER_SOURCE);
            let extra = ns_n(MAX_LIVE_NAMESPACES_PER_SOURCE);
            store.enroll(src(), &extra, "op", NOW + 1, NOW).unwrap();
            assert_eq!(
                store.insert_ns(&extra, raw("e", "op", 0), NOW),
                Err(NsError::NamespaceQuota),
                "the 17th live namespace from one source"
            );
            assert!(store.list_ns(&extra, None, NOW).unwrap().is_empty());
            assert_eq!(held_by(&store, src()), MAX_LIVE_NAMESPACES_PER_SOURCE);
            assert_eq!(
                idle_len(&store),
                1,
                "the refused namespace stays an idle slot"
            );

            store
                .insert_ns(&ns_n(0), raw("e", "op", 5_000), NOW)
                .expect("a namespace that already holds a slot keeps posting");
            let other = ns_n(MAX_LIVE_NAMESPACES_PER_SOURCE + 1);
            store.enroll(src_n(2), &other, "op", NOW + 1, NOW).unwrap();
            store.insert_ns(&other, raw("e", "op", 0), NOW).unwrap();
        }

        #[::core::prelude::v1::test]
        fn quota_is_released_when_envelopes_expire_and_retaken_on_a_later_post() {
            let store = RevocationStore::new();
            create_live(&store, src(), 0, MAX_LIVE_NAMESPACES_PER_SOURCE);
            let later = NOW + REVOCATION_TTL_MS + GLOBAL_SWEEP_INTERVAL_MS;
            store.list_ns(&ns_n(0), None, later).unwrap();
            assert_eq!(held_by(&store, src()), 0, "expiry released every slot");

            for i in 0..MAX_LIVE_NAMESPACES_PER_SOURCE {
                let ns = ns_n(100 + i);
                store.enroll(src(), &ns, "op", later, later).unwrap();
                store.insert_ns(&ns, raw("e", "op", i), later).unwrap();
            }
            assert_eq!(held_by(&store, src()), MAX_LIVE_NAMESPACES_PER_SOURCE);
            assert_eq!(
                store.insert_ns(&ns_n(0), raw("e", "op", 9_999), later),
                Err(NsError::NamespaceQuota),
                "an expired namespace cannot come back live past its source's quota"
            );
            assert!(store.list_ns(&ns_n(0), None, later).unwrap().is_empty());
        }

        #[::core::prelude::v1::test]
        fn concurrent_first_posts_cannot_overshoot_the_quota() {
            for round in 0..50 {
                let store = RevocationStore::new();
                create_live(&store, src(), 0, MAX_LIVE_NAMESPACES_PER_SOURCE - 1);
                let racers = [
                    MAX_LIVE_NAMESPACES_PER_SOURCE - 1,
                    MAX_LIVE_NAMESPACES_PER_SOURCE,
                ];
                for i in racers {
                    store.enroll(src(), &ns_n(i), "op", NOW + 1, NOW).unwrap();
                }
                let barrier = std::sync::Barrier::new(racers.len());
                let results: Vec<_> = std::thread::scope(|scope| {
                    let handles: Vec<_> = racers
                        .into_iter()
                        .map(|i| {
                            let (store, barrier) = (&store, &barrier);
                            scope.spawn(move || {
                                barrier.wait();
                                store.insert_ns(&ns_n(i), raw("e", "op", i), NOW)
                            })
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
                assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{round}");
                assert!(results.contains(&Err(NsError::NamespaceQuota)), "{round}");
                assert_eq!(held_by(&store, src()), MAX_LIVE_NAMESPACES_PER_SOURCE);
            }
        }

        /// The idle, source and expiry indexes agree with the namespaces they describe.
        fn assert_indexes_consistent(store: &RevocationStore) {
            let inner = store.lock_ns();
            let idle = inner
                .by_ns
                .values()
                .filter(|s| s.usage.entries == 0)
                .count();
            let holders = inner.by_ns.values().filter(|s| s.holds_slot).count();
            let filed = inner
                .by_ns
                .values()
                .filter(|s| s.expiry_at.is_some())
                .count();
            assert_eq!(inner.idle.len(), idle);
            assert_eq!(inner.sources.values().sum::<usize>(), holders);
            assert_eq!(inner.expiry.len(), filed);
            for space in inner.by_ns.values() {
                assert_eq!(space.expiry_at.is_some(), !space.signers.is_empty());
                assert_eq!(space.holds_slot, space.usage.entries > 0);
            }
        }

        #[::core::prelude::v1::test]
        fn expired_but_unswept_envelopes_cause_no_false_quota() {
            let store = RevocationStore::new();
            create_live(&store, src(), 0, MAX_LIVE_NAMESPACES_PER_SOURCE);
            // A periodic sweep has just run, so nothing is reaped for another minute.
            let almost = NOW + REVOCATION_TTL_MS - 1;
            store.list_ns(&ns_n(0), None, almost).unwrap();
            let due = NOW + REVOCATION_TTL_MS;
            let fresh = ns_n(100);
            store.enroll(src(), &fresh, "op", due, due).unwrap();
            store
                .insert_ns(&fresh, raw("e", "op", 100), due)
                .expect("the source's 16 envelopes expired, so this is not a 17th live namespace");
            assert_eq!(held_by(&store, src()), 1);
            assert_indexes_consistent(&store);
        }

        #[::core::prelude::v1::test]
        fn expired_but_unswept_envelopes_cause_no_false_capacity() {
            let store = open_store();
            for i in 0..MAX_NAMESPACES {
                store.enroll(src(), &ns_n(i), "op", NOW + 1, NOW).unwrap();
                store.insert_ns(&ns_n(i), raw("e", "op", i), NOW).unwrap();
            }
            let almost = NOW + REVOCATION_TTL_MS - 1;
            store.list_ns(&ns_n(0), None, almost).unwrap();
            let due = NOW + REVOCATION_TTL_MS;
            let newcomer = "f".repeat(64);
            store
                .enroll(src(), &newcomer, "op", due, due)
                .expect("every namespace is idle at `due`, so one is evicted instead of a 503");
            assert_eq!(store.namespace_count(), MAX_NAMESPACES);
            assert_indexes_consistent(&store);

            let store = RevocationStore::new();
            exhaust_shared_pool(&store);
            store.list_ns(&ns_n(0), None, almost).unwrap();
            store
                .insert_ns(&ns_n(0), raw("e", "op0", 999_999), due)
                .expect("the shared pool is empty at `due`, so this is not a 503");
            assert_indexes_consistent(&store);
        }

        #[::core::prelude::v1::test]
        fn indexes_stay_consistent_through_posts_expiry_and_eviction() {
            let store = open_store();
            create_live(&store, src(), 0, 20);
            assert_indexes_consistent(&store);
            let mid = NOW + 1_000;
            store.insert_ns(&ns_n(3), raw("e", "op", 700), mid).unwrap();
            let due = NOW + REVOCATION_TTL_MS;
            store.list_ns(&ns_n(0), None, due).unwrap();
            assert_indexes_consistent(&store);
            assert_eq!(
                held_by(&store, src()),
                1,
                "only ns 3 still has a live envelope"
            );
            store.enroll(src(), &ns_n(50), "op", due, due).unwrap();
            assert_indexes_consistent(&store);
            store
                .list_ns(&ns_n(3), None, mid + REVOCATION_TTL_MS)
                .unwrap();
            assert_eq!(held_by(&store, src()), 0);
            assert_indexes_consistent(&store);
        }

        #[::core::prelude::v1::test]
        fn the_source_table_is_bounded_without_evicting_live_counts() {
            let tight = RevocationStore::with_limits(Limits {
                max_tracked_sources: 2,
                ..Limits::default()
            });
            create_live(&tight, src_n(1), 0, 1);
            create_live(&tight, src_n(2), 1, 1);
            tight
                .enroll(src_n(3), &ns_n(2), "op", NOW + 1, NOW)
                .unwrap();
            assert_eq!(
                tight.insert_ns(&ns_n(2), raw("e", "op", 2), NOW),
                Err(ApiError::Capacity.into()),
                "a full table refuses a new source's first post instead of evicting counts"
            );
            assert!(tight.list_ns(&ns_n(2), None, NOW).unwrap().is_empty());
            assert_eq!(held_by(&tight, src_n(1)), 1);
            assert_eq!(held_by(&tight, src_n(2)), 1);
            create_live(&tight, src_n(1), 3, 1);
            assert_eq!(held_by(&tight, src_n(1)), 2);
        }

        #[::core::prelude::v1::test]
        fn sources_are_ipv4_32_and_ipv6_64() {
            let key = |s: &str| SourceKey::of(s.parse().unwrap());
            assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
            assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
            assert_ne!(key("10.0.0.1"), key("10.0.0.2"));
            assert_eq!(key("10.0.0.1"), key("::ffff:10.0.0.1"));
            assert_ne!(key("0.0.0.1"), key("::1"));
        }

        #[::core::prelude::v1::test]
        fn eviction_cannot_reopen_a_captured_enrollment() {
            let store = open_store();
            let (victim, other) = (ns_n(0), "f".repeat(64));
            store.enroll(src(), &victim, "op", NOW, NOW).unwrap();
            for i in 1..MAX_NAMESPACES {
                let at = NOW + i as u64;
                store.enroll(src(), &ns_n(i), "op", at, at).unwrap();
            }
            let later = NOW + 1 + MAX_NAMESPACES as u64;
            store.enroll(src(), &other, "op", later, later).unwrap();
            assert_eq!(
                store.list_ns(&victim, None, later),
                Err(ApiError::Forbidden("signer_not_enrolled")),
                "the victim namespace was evicted and forgot its high-water mark"
            );

            let after_window = NOW + ENROLL_MAX_AGE_MS + 1;
            assert_eq!(
                store.enroll(src(), &victim, "op", NOW, after_window),
                Err(ApiError::Conflict("stale_enrollment").into())
            );
            assert_eq!(
                store.list_ns(&victim, None, after_window),
                Err(ApiError::Forbidden("signer_not_enrolled"))
            );
            store
                .enroll(src(), &victim, "op", after_window, after_window)
                .unwrap();
            assert!(store.list_ns(&victim, None, after_window).is_ok());
        }

        /// Fills the shared pool through namespaces `0..`, returning how many were used.
        fn exhaust_shared_pool(store: &RevocationStore) -> usize {
            let mut used = 0;
            loop {
                let ns = ns_n(used);
                used += 1;
                for o in 0..MAX_SIGNERS_PER_NAMESPACE {
                    store
                        .enroll(src(), &ns, &format!("op{o}"), NOW + o as u64 + 1, NOW)
                        .unwrap();
                }
                for o in 0..MAX_SIGNERS_PER_NAMESPACE {
                    for i in 0..MAX_PER_SIGNER {
                        let envelope = raw("e", &format!("op{o}"), i);
                        match store.insert_ns(&ns, envelope, NOW) {
                            Ok(()) => {}
                            Err(NsError::Api(ApiError::Capacity)) => return used,
                            Err(other) => panic!("{other:?}"),
                        }
                    }
                }
            }
        }

        #[::core::prelude::v1::test]
        fn reservation_survives_other_namespaces_filling_the_shared_pool() {
            let store = open_store();
            let used = exhaust_shared_pool(&store);
            assert_eq!(
                store.lock_ns().shared,
                Totals {
                    entries: MAX_NS_SHARED_ENTRIES,
                    replay: MAX_NS_SHARED_REPLAY,
                }
            );

            let fresh = ns_n(used + 1);
            store.enroll(src(), &fresh, "op", NOW + 1, NOW).unwrap();
            for i in 0..NS_RESERVED_ENTRIES {
                store
                    .insert_ns(&fresh, raw("e", "op", i), NOW)
                    .unwrap_or_else(|e| panic!("reserved post {i}: {e:?}"));
            }
            assert_eq!(
                store.insert_ns(&fresh, raw("e", "op", NS_RESERVED_ENTRIES), NOW),
                Err(ApiError::Capacity.into()),
                "past the reservation the shared pool still applies"
            );
            assert_eq!(
                store.insert_ns(&fresh, raw("e", "op", 0), NOW),
                Err(ApiError::Conflict("replay").into())
            );
            assert_eq!(
                store.insert_ns(&ns_n(0), raw("e", "op0", 999_999), NOW),
                Err(ApiError::Capacity.into())
            );
            assert_eq!(store.list_ns(&fresh, None, NOW).unwrap().len(), 8);
            assert_eq!(
                store.lock_ns().shared,
                Totals {
                    entries: MAX_NS_SHARED_ENTRIES,
                    replay: MAX_NS_SHARED_REPLAY,
                },
                "the reservation is not charged to the shared pool"
            );

            let expired = NOW + REVOCATION_TTL_MS + GLOBAL_SWEEP_INTERVAL_MS;
            store.list_ns(&fresh, None, expired).unwrap();
            assert_eq!(store.lock_ns().shared, Totals::default());
        }

        #[::core::prelude::v1::test]
        fn signer_log_releases_capacity_after_a_sweep() {
            let mut log = SignerLog::default();
            for i in 0..MAX_REPLAY_PER_SIGNER {
                log.push(raw("e", "op", i), 1_000);
            }
            log.push(raw("e", "op", MAX_REPLAY_PER_SIGNER), 2_000);
            let peak = (
                log.entries.capacity(),
                log.replay.capacity(),
                log.nonces.capacity(),
            );
            assert!(peak.0 >= MAX_PER_SIGNER && peak.1 >= MAX_REPLAY_PER_SIGNER);

            let removed = log.sweep(1_000 + REVOCATION_TTL_MS);
            assert_eq!(removed.replay, MAX_REPLAY_PER_SIGNER);
            assert_eq!(
                (log.entries.len(), log.replay.len(), log.nonces.len()),
                (1, 1, 1)
            );
            assert!(
                log.entries.capacity() < peak.0 / 4,
                "{}",
                log.entries.capacity()
            );
            assert!(
                log.replay.capacity() < peak.1 / 4,
                "{}",
                log.replay.capacity()
            );
            assert!(
                log.nonces.capacity() < peak.2 / 4,
                "{}",
                log.nonces.capacity()
            );
        }

        #[::core::prelude::v1::test]
        fn small_signer_logs_stay_near_exact_capacity_through_partial_expiry() {
            for records in [2usize, 3, 4, 5, 9, 17] {
                let mut log = SignerLog::default();
                log.push(raw("e", "op", 0), 1_000);
                for i in 1..records {
                    log.push(raw("e", "op", i), 2_000);
                    let len = log.entries.len();
                    assert!(log.entries.capacity() < 2 * len.max(2), "{records}: {len}");
                    assert!(log.replay.capacity() < 2 * len.max(2), "{records}: {len}");
                }
                let removed = log.sweep(1_000 + REVOCATION_TTL_MS);
                assert_eq!((removed.entries, removed.replay), (1, 1));
                let len = records - 1;
                assert_eq!(log.entries.len(), len);
                assert!(log.entries.capacity() <= len + 1, "{records}");
                assert!(log.replay.capacity() <= len + 1, "{records}");
                assert!(log.nonces.capacity() <= 2 * len + 3, "{records}");
            }
        }

        #[::core::prelude::v1::test]
        fn records_received_out_of_order_still_expire_on_their_own_time() {
            let mut log = SignerLog::default();
            log.push(raw("e", "op", 1), 2_000);
            log.push(raw("e", "op", 2), 1_000);
            let times: Vec<_> = log.replay.iter().map(|(_, at)| *at).collect();
            assert_eq!(times, [1_000, 2_000], "queues stay in receipt-time order");
            let removed = log.sweep(1_000 + REVOCATION_TTL_MS);
            assert_eq!((removed.entries, removed.replay), (1, 1));
            assert_eq!(log.entries.len(), 1);
            assert_eq!(log.entries[0].received_at_ms, 2_000);

            // A full log keeps its newest envelopes, so an older arrival is the one evicted.
            let mut log = SignerLog::default();
            for i in 0..MAX_PER_SIGNER {
                log.push(raw("e", "op", i), 5_000 + i as u64);
            }
            log.push(raw("e", "op", 9_000), 1_000);
            assert_eq!(log.entries.len(), MAX_PER_SIGNER);
            assert_eq!(log.entries[0].received_at_ms, 5_000);
            assert_eq!(
                log.replay.len(),
                MAX_PER_SIGNER + 1,
                "its nonce is still remembered"
            );
        }

        #[::core::prelude::v1::test]
        fn stores_expire_a_record_stored_after_a_newer_one() {
            let store = open_store();
            let ns = ns_n(1);
            store.enroll(src(), &ns, "op", NOW, NOW).unwrap();
            store
                .insert_ns(&ns, raw("e", "op", 1), NOW + 1_000)
                .unwrap();
            store.insert_ns(&ns, raw("e", "op", 2), NOW).unwrap();
            let listed = store
                .list_ns(&ns, None, NOW + REVOCATION_TTL_MS)
                .expect("namespace");
            assert_eq!(listed.len(), 1, "the older record expired on time");
            assert_eq!(listed[0].issued_at_ms, 1);
            assert_indexes_consistent(&store);
        }

        #[::core::prelude::v1::test]
        fn the_clock_is_read_inside_the_critical_section() {
            let store = RevocationStore::new();
            let ns = ns_n(1);
            store.enroll(src(), &ns, "op", NOW, NOW).unwrap();
            store
                .insert_ns_now(&ns, raw("e", "op", 1), || {
                    assert!(store.ns.try_lock().is_err(), "the lock is held");
                    NOW
                })
                .unwrap();
        }

        /// Enrolls `op` in the store directly, leaving the per-IP bucket full.
        fn enrolled(h: &TestHarness) -> (SigningKey, String, String) {
            let (env, op) = keys();
            let ns = ns_of(&env);
            h.state
                .revocations
                .enroll(src(), &ns, &pub_b64(&op), NOW, NOW)
                .unwrap();
            let uri = format!("/v2/ns/{ns}/revocations");
            (op, ns, uri)
        }

        #[actix_web::test]
        async fn bad_or_tampered_signature_is_rejected() {
            let h = harness(Config::default());
            let (op, ns, uri) = enrolled(&h);
            let good = signed_v2(&op, &ns, "env1", "dev1", 1);
            let tampered = [
                RevocationEnvelope {
                    device_id: "dev2".into(),
                    ..good.clone()
                },
                RevocationEnvelope {
                    issued_at_ms: 11,
                    ..good.clone()
                },
                RevocationEnvelope {
                    environment_id: "env2".into(),
                    ..good.clone()
                },
                RevocationEnvelope {
                    nonce_b64: nonce(2),
                    ..good.clone()
                },
                RevocationEnvelope {
                    operator_pub_b64: pub_b64(&SigningKey::from_bytes(&[3; 32])),
                    ..good.clone()
                },
                RevocationEnvelope {
                    signature_b64: "AAAA".into(),
                    ..good.clone()
                },
                RevocationEnvelope {
                    operator_pub_b64: "not*base64".into(),
                    ..good.clone()
                },
            ];
            for envelope in tampered {
                let (status, body) = post(&h, &uri, &envelope).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(body, serde_json::json!({"error": "bad_signature"}));
            }
            assert_eq!(h.state.metrics.get(Counter::Revocations), 0);
            assert_eq!(h.state.revocations.list_ns(&ns, None, NOW), Ok(vec![]));
        }

        #[actix_web::test]
        async fn invalid_ids_and_nonce_are_validation_errors() {
            let h = harness(Config::default());
            let (op, ns, uri) = enrolled(&h);
            let good = signed_v2(&op, &ns, "env1", "dev1", 1);
            let bad_env = signed_v2(&op, &ns, "env/1", "dev1", 1);
            let bad_device = signed_v2(&op, &ns, "env1", "dev/1", 1);
            let bad_nonce = RevocationEnvelope {
                nonce_b64: "!!".into(),
                ..good
            };
            for (envelope, code) in [
                (bad_env, "invalid_id"),
                (bad_device, "invalid_id"),
                (bad_nonce, "invalid_nonce"),
            ] {
                let (status, body) = post(&h, &uri, &envelope).await;
                assert_eq!(
                    (status, body["error"].as_str()),
                    (StatusCode::BAD_REQUEST, Some(code))
                );
            }
        }

        #[actix_web::test]
        async fn post_is_rate_limited_before_the_body_is_read_and_the_body_is_capped() {
            let h = harness(Config::default());
            let (op, ns, uri) = enrolled(&h);
            for i in 0..ratelimit::BUCKET_CAPACITY as usize {
                let envelope = signed_v2(&op, &ns, "env1", "dev1", i);
                assert_eq!(post(&h, &uri, &envelope).await.0, StatusCode::ACCEPTED);
            }
            let app = test::init_service(build_app(h.state.clone())).await;
            let oversized = || {
                test::TestRequest::post()
                    .uri(&uri)
                    .set_payload(vec![b'x'; MAX_BODY_BYTES + 1])
                    .to_request()
            };
            let resp = test::call_service(&app, oversized()).await;
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().contains_key("retry-after"));
            let body: serde_json::Value = test::read_body_json(resp).await;
            assert_eq!(body["error"], "rate_limited");
            assert_eq!(h.state.metrics.get(Counter::RateLimited), 1);
            assert_eq!(
                h.state.metrics.get(Counter::Revocations),
                u64::from(ratelimit::BUCKET_CAPACITY)
            );

            h.clock.advance(ratelimit::BUCKET_REFILL_WINDOW_MS);
            let resp = test::call_service(&app, oversized()).await;
            assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
            let body: serde_json::Value = test::read_body_json(resp).await;
            assert_eq!(body["error"], "payload_too_large");
        }

        #[::core::prelude::v1::test]
        fn eviction_past_the_operator_bound_keeps_the_nonce_until_the_ttl() {
            let store = RevocationStore::new();
            let ns = ns_n(1);
            store.enroll(src(), &ns, "op", NOW, NOW).unwrap();
            for i in 0..=MAX_PER_SIGNER {
                store.insert_ns(&ns, raw("e", "op", i), NOW).unwrap();
            }
            let almost = NOW + REVOCATION_TTL_MS - 1;
            let held = store.list_ns(&ns, None, almost).unwrap();
            assert_eq!(held.len(), MAX_PER_SIGNER);
            assert_eq!(held[0].issued_at_ms, 1, "the oldest was evicted");
            assert_eq!(store.counts_by_environment(almost)["e"], MAX_PER_SIGNER);
            assert_eq!(
                store.insert_ns(&ns, raw("e", "op", 0), almost),
                Err(ApiError::Conflict("replay").into())
            );

            let due = NOW + REVOCATION_TTL_MS;
            assert!(store.counts_by_environment(due).is_empty());
            assert_eq!(store.list_ns(&ns, None, due), Ok(vec![]));
            assert!(store.lock_ns().by_ns[&ns].signers.is_empty());
            store.insert_ns(&ns, raw("e", "op", 0), due).unwrap();
        }

        #[::core::prelude::v1::test]
        fn a_full_replay_table_rejects_instead_of_forgetting_and_spares_other_operators() {
            let store = RevocationStore::new();
            let ns = ns_n(1);
            store.enroll(src(), &ns, "quiet", NOW, NOW).unwrap();
            store.enroll(src(), &ns, "flood", NOW + 1, NOW).unwrap();
            let quiet = raw("e", "quiet", 0);
            store.insert_ns(&ns, quiet.clone(), NOW).unwrap();
            for i in 0..MAX_REPLAY_PER_SIGNER {
                store.insert_ns(&ns, raw("e", "flood", i), NOW).unwrap();
            }
            let next = raw("e", "flood", MAX_REPLAY_PER_SIGNER);
            assert_eq!(
                store.insert_ns(&ns, next.clone(), NOW),
                Err(ApiError::Capacity.into())
            );
            assert_eq!(
                store.insert_ns(&ns, raw("e", "flood", 0), NOW),
                Err(ApiError::Conflict("replay").into())
            );

            let held = store.list_ns(&ns, None, NOW).unwrap();
            assert_eq!(held.len(), MAX_PER_SIGNER + 1);
            assert!(held.contains(&quiet), "a flood evicts only its own entries");
            assert_eq!(
                store.insert_ns(&ns, quiet, NOW),
                Err(ApiError::Conflict("replay").into())
            );
            store.insert_ns(&ns, raw("e", "quiet", 1), NOW).unwrap();
            store.insert_ns(&ns, next, NOW + REVOCATION_TTL_MS).unwrap();
        }

        #[actix_web::test]
        async fn rejected_http_enrollment_leaves_the_namespace_unknown() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let ns = ns_of(&env);
            let uri = format!("/v2/ns/{ns}/signers");
            for (n, issued_at_ms) in [0, 1, TEST_START_MS - ENROLL_MAX_AGE_MS - 1]
                .into_iter()
                .enumerate()
            {
                let (status, body) =
                    post(&h, &uri, &enrollment_at(&env, &ns, &op, issued_at_ms, n)).await;
                assert_eq!(
                    (status, body["error"].as_str()),
                    (StatusCode::CONFLICT, Some("stale_enrollment"))
                );
            }
            let (status, body) = get_list(&h, &format!("/v2/ns/{ns}/revocations")).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::FORBIDDEN, Some("signer_not_enrolled"))
            );
            assert_eq!(h.state.revocations.namespace_count(), 0);
            assert_eq!(
                post(&h, &uri, &enrollment(&env, &ns, &op, 9)).await.0,
                StatusCode::OK
            );
        }

        #[actix_web::test]
        async fn malformed_queries_still_consume_the_ip_bucket() {
            let h = harness(Config::default());
            let uri = format!("/v2/ns/{}/revocations", "a".repeat(64));
            for (i, query) in [
                "since_ms=abc",
                "since_ms=-1",
                "bogus=1",
                "since_ms=1&since_ms=x",
            ]
            .into_iter()
            .cycle()
            .take(ratelimit::BUCKET_CAPACITY as usize)
            .enumerate()
            {
                let (status, body) = get_list(&h, &format!("{uri}?{query}")).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{i} {query}");
                assert!(
                    ["invalid_query", "unknown_field"].contains(&body["error"].as_str().unwrap()),
                    "{body}"
                );
            }
            let (status, body) = get_list(&h, &format!("{uri}?since_ms=abc")).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
            );
            assert_eq!(h.state.metrics.get(Counter::RateLimited), 1);
        }

        #[actix_web::test]
        async fn v2_routes_go_through_the_per_ip_bucket() {
            let h = harness(Config::default());
            let ns = "a".repeat(64);
            let mut limited = false;
            for _ in 0..64 {
                let (status, _) = get_list(&h, &format!("/v2/ns/{ns}/revocations")).await;
                if status == StatusCode::TOO_MANY_REQUESTS {
                    limited = true;
                    break;
                }
            }
            assert!(limited);
        }
    }
}
