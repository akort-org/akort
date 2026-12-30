//! Signed operator revocation relay: verify, dedupe, store verbatim, serve back.
//!
//! Retention, eviction and replay are isolated per `(environment_id, operator_pub_b64)`, so an
//! unrelated self-signed signer can never evict a genuine signer's envelopes or nonces.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;

use actix_web::{HttpRequest, HttpResponse, web};

use crate::error::ApiError;
use crate::metrics::Counter;
use crate::state::AppState;
use crate::wire::{
    self, NsRevocationListQuery, RevocationAccepted, RevocationEnvelope, RevocationListQuery,
    RevocationListResponse, SignerEnrolled, SignerEnrollment, is_valid_id,
};
use crate::{crypto, ratelimit, read_body};

pub const MAX_PER_SIGNER: usize = 256;
pub const MAX_REPLAY_PER_SIGNER: usize = 1024;
pub const MAX_SIGNERS_PER_ENVIRONMENT: usize = 16;
/// Bounds v1 environments and, separately, v2 namespaces.
pub const MAX_ENVIRONMENTS: usize = 10_000;
pub const MAX_REVOCATIONS_TOTAL: usize = 100_000;
/// Every stored envelope has a replay record, so this also bounds envelopes.
pub const MAX_REPLAY_TOTAL: usize = 100_000;
/// Each v2 namespace may hold this many envelopes and this many replay records outside the shared
/// pools, so a flood in other namespaces can never starve an enrolled operator's first posts.
pub const NS_RESERVED_ENTRIES: usize = 8;
/// v2 envelopes and replay records above the per-namespace reservations, across all namespaces.
pub const MAX_NS_SHARED_ENTRIES: usize = 10_000;
pub const MAX_NS_SHARED_REPLAY: usize = 10_000;
/// An enrollment's signed `issued_at_ms` must be in `[now - ENROLL_MAX_AGE_MS, now +
/// ENROLL_MAX_SKEW_MS]`. Evicting a namespace forgets its high-water mark, so this window bounds
/// how long a captured enrollment can be replayed afterwards, in constant space. The window is
/// asymmetric because a future-dated enrollment would also pin the high-water mark ahead of every
/// honest enrollment, while a daemon's clock is only ever a little off.
pub const ENROLL_MAX_AGE_MS: u64 = 5 * 60 * 1000;
pub const ENROLL_MAX_SKEW_MS: u64 = 30 * 1000;
/// Live v2 namespaces one source (IPv4 /32 or IPv6 /64) may have created. Namespaces are free to
/// mint, and one live envelope makes a namespace unevictable, so without this one client could pin
/// every slot.
pub const MAX_LIVE_NAMESPACES_PER_SOURCE: usize = 16;
/// Bounds the per-source table; it can only fill if every namespace slot is held.
pub const MAX_TRACKED_SOURCES: usize = MAX_ENVIRONMENTS;
const MAX_BODY_BYTES: usize = 4 * 1024;
pub const REVOCATION_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const GLOBAL_SWEEP_INTERVAL_MS: u64 = 60_000;
const OPERATOR_KEY_BYTES: usize = 32;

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

    /// Records one envelope and its nonce, filed by `now_ms`; true when no envelope was added to
    /// the count because the signer's oldest was evicted to stay within [`MAX_PER_SIGNER`]. Both
    /// queues stay sorted by receipt time even if calls arrive out of order (clock steps), which
    /// the front-popping sweep relies on: an older record queued behind a newer one would
    /// otherwise outlive its expiry. The queues grow 1, 2, 4, ... instead of taking the four-slot
    /// minimum: signers are attacker-chosen, so tiny logs are the worst case.
    fn push(&mut self, envelope: RevocationEnvelope, now_ms: u64) -> bool {
        self.nonces.insert(envelope.nonce_b64.clone(), now_ms);
        grow_exact(&mut self.replay);
        let at = self.replay.partition_point(|(_, at)| *at <= now_ms);
        self.replay.insert(at, (envelope.nonce_b64.clone(), now_ms));
        let mut at = self.entries.partition_point(|r| r.received_at_ms <= now_ms);
        let evicts = self.entries.len() >= MAX_PER_SIGNER;
        if evicts {
            if at == 0 {
                // Older than everything held, so it is the one a full log evicts.
                return true;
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
        evicts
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

    fn live_entries(&self, now_ms: u64) -> usize {
        self.entries
            .iter()
            .filter(|r| !expired(r.received_at_ms, now_ms))
            .count()
    }
}

#[derive(Debug, Default)]
struct EnvLog {
    signers: HashMap<String, SignerLog>,
}

impl EnvLog {
    fn sweep(&mut self, now_ms: u64) -> Totals {
        let mut removed = Totals::default();
        self.signers.retain(|_, log| {
            removed.add(log.sweep(now_ms));
            !log.replay.is_empty()
        });
        removed
    }
}

#[derive(Debug, Default)]
struct RevocationInner {
    by_env: HashMap<String, EnvLog>,
    totals: Totals,
    last_global_sweep_ms: u64,
}

impl RevocationInner {
    fn sweep_all(&mut self, now_ms: u64) {
        let mut removed = Totals::default();
        self.by_env.retain(|_, log| {
            removed.add(log.sweep(now_ms));
            !log.signers.is_empty()
        });
        self.totals.sub(removed);
        self.last_global_sweep_ms = now_ms;
    }

    fn sweep_env(&mut self, environment_id: &str, now_ms: u64) {
        if let Some(log) = self.by_env.get_mut(environment_id) {
            let removed = log.sweep(now_ms);
            if log.signers.is_empty() {
                self.by_env.remove(environment_id);
            }
            self.totals.sub(removed);
        }
    }

    fn is_replay(&self, envelope: &RevocationEnvelope) -> bool {
        self.by_env
            .get(&envelope.environment_id)
            .and_then(|env| env.signers.get(&envelope.operator_pub_b64))
            .is_some_and(|log| log.nonces.contains_key(&envelope.nonce_b64))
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

/// A v2 failure: a plain [`ApiError`], or the per-source quota, which has no `ApiError` code.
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

/// One v2 namespace. Only operators enrolled by the namespace's `env_pub` may post into it.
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

/// v2 state, fully separate from v1: per-`ns` storage, replay and caps.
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
    inner: Mutex<RevocationInner>,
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
        crate::state::lock_healthy(&self.inner) && crate::state::lock_healthy(&self.ns)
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
                && space.operators.len() >= MAX_SIGNERS_PER_ENVIRONMENT
            {
                return Err(ApiError::Capacity.into());
            }
            space.enroll_high_water_ms = issued_at_ms;
            space.operators.insert(operator_pub_b64.to_owned());
            space.last_active_ms = now_ms;
            reindex(idle, ns, space);
            return Ok(());
        }
        if by_ns.len() >= MAX_ENVIRONMENTS && !inner.evict_idle() {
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

    /// Stores a signature-verified v2 envelope from an enrolled operator of `ns`. A namespace's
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

    /// Unexpired v2 envelopes per `environment_id`, summed across namespaces.
    pub fn ns_counts_by_environment(&self, now_ms: u64) -> BTreeMap<String, usize> {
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

    fn lock(&self) -> std::sync::MutexGuard<'_, RevocationInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stores a signature-verified envelope verbatim. Evicts the signer's oldest envelope past
    /// 256; rejects with `Capacity` (global caps included) rather than evicting another signer or
    /// forgetting a nonce. All rejections happen before any state is created.
    pub fn insert(&self, envelope: RevocationEnvelope, now_ms: u64) -> Result<(), ApiError> {
        self.insert_now(envelope, || now_ms)
    }

    /// [`insert`](Self::insert) reading the clock inside the critical section, so concurrent
    /// posts are stamped in the order they are stored.
    pub fn insert_now(
        &self,
        envelope: RevocationEnvelope,
        now: impl FnOnce() -> u64,
    ) -> Result<(), ApiError> {
        let mut inner = self.lock();
        let now_ms = now();
        if now_ms.saturating_sub(inner.last_global_sweep_ms) >= GLOBAL_SWEEP_INTERVAL_MS {
            inner.sweep_all(now_ms);
        } else {
            inner.sweep_env(&envelope.environment_id, now_ms);
        }
        if inner.is_replay(&envelope) {
            return Err(ApiError::Conflict("replay"));
        }
        if inner.totals.entries >= MAX_REVOCATIONS_TOTAL || inner.totals.replay >= MAX_REPLAY_TOTAL
        {
            return Err(ApiError::Capacity);
        }
        if !inner.by_env.contains_key(&envelope.environment_id) {
            if inner.by_env.len() >= MAX_ENVIRONMENTS {
                inner.sweep_all(now_ms);
            }
            if inner.by_env.len() >= MAX_ENVIRONMENTS {
                return Err(ApiError::Capacity);
            }
        }
        let env_log = inner
            .by_env
            .entry(envelope.environment_id.clone())
            .or_default();
        let known_signer = env_log.signers.contains_key(&envelope.operator_pub_b64);
        if !known_signer && env_log.signers.len() >= MAX_SIGNERS_PER_ENVIRONMENT {
            return Err(ApiError::Capacity);
        }
        let log = env_log
            .signers
            .entry(envelope.operator_pub_b64.clone())
            .or_default();
        if log.nonces.contains_key(&envelope.nonce_b64) {
            return Err(ApiError::Conflict("replay"));
        }
        if log.replay.len() >= MAX_REPLAY_PER_SIGNER {
            return Err(ApiError::Capacity);
        }
        let evicted = log.push(envelope, now_ms);
        inner.totals.add(Totals {
            entries: usize::from(!evicted),
            replay: 1,
        });
        Ok(())
    }

    /// Envelopes with `issued_at_ms >= since_ms`, sorted by `issued_at_ms` ascending; only
    /// `operator_pub_b64`'s envelopes when given, otherwise all signers merged.
    pub fn list(
        &self,
        environment_id: &str,
        since_ms: Option<u64>,
        operator_pub_b64: Option<&str>,
        now_ms: u64,
    ) -> Vec<RevocationEnvelope> {
        let mut inner = self.lock();
        inner.sweep_env(environment_id, now_ms);
        let Some(env_log) = inner.by_env.get(environment_id) else {
            return Vec::new();
        };
        let since = since_ms.unwrap_or(0);
        let mut out: Vec<RevocationEnvelope> = env_log
            .signers
            .iter()
            .filter(|(operator, _)| {
                operator_pub_b64.is_none_or(|wanted| wanted == operator.as_str())
            })
            .flat_map(|(_, log)| log.entries.iter().map(|r| &r.envelope))
            .filter(|e| e.issued_at_ms >= since)
            .cloned()
            .collect();
        out.sort_by_key(|e| e.issued_at_ms);
        out
    }

    /// Unexpired envelopes per environment across signers (TTL measured from `received_at_ms`).
    pub fn counts_by_environment(&self, now_ms: u64) -> BTreeMap<String, usize> {
        let inner = self.lock();
        inner
            .by_env
            .iter()
            .map(|(env, log)| {
                let live = log.signers.values().map(|s| s.live_entries(now_ms)).sum();
                (env.clone(), live)
            })
            .filter(|(_, n)| *n > 0)
            .collect()
    }
}

/// `POST /v1/revocations` → 202 `RevocationAccepted`. The body is read only after the per-IP
/// rate-limit gate admits the request.
pub async fn post(
    state: web::Data<AppState>,
    req: HttpRequest,
    payload: web::Payload,
) -> Result<HttpResponse, ApiError> {
    ratelimit::admit(&state, &req)?;
    let body = read_body(payload, MAX_BODY_BYTES).await?;
    let envelope: RevocationEnvelope = wire::parse_json(&body)?;
    envelope.validate()?;
    let message = crypto::revocation_message(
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
    state.revocations.insert_now(envelope, || state.now_ms())?;
    state.metrics.inc(Counter::Revocations);
    Ok(HttpResponse::Accepted().json(RevocationAccepted { accepted: true }))
}

/// `GET /v1/revocations/{environment_id}?since_ms=&operator_pub_b64=` → 200 `RevocationListResponse`.
pub async fn list(
    state: web::Data<AppState>,
    environment_id: web::Path<String>,
    query: web::Query<RevocationListQuery>,
) -> Result<HttpResponse, ApiError> {
    let environment_id = environment_id.into_inner();
    if !is_valid_id(&environment_id) {
        return Err(ApiError::Validation("invalid_id"));
    }
    if let Some(operator) = query.operator_pub_b64.as_deref() {
        let is_key = crypto::b64_decode(operator).is_ok_and(|b| b.len() == OPERATOR_KEY_BYTES);
        if !is_key {
            return Err(ApiError::Validation("invalid_query"));
        }
    }
    let revocations = state.revocations.list(
        &environment_id,
        query.since_ms,
        query.operator_pub_b64.as_deref(),
        state.now_ms(),
    );
    Ok(HttpResponse::Ok().json(RevocationListResponse { revocations }))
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

    fn signed(
        sk: &SigningKey,
        env: &str,
        device: &str,
        issued_at_ms: u64,
        nonce: &str,
    ) -> RevocationEnvelope {
        let msg = crypto::revocation_message(env, device, issued_at_ms, nonce);
        RevocationEnvelope {
            environment_id: env.into(),
            device_id: device.into(),
            operator_pub_b64: crypto::b64_encode(sk.verifying_key().as_bytes()),
            issued_at_ms,
            nonce_b64: nonce.into(),
            signature_b64: crypto::b64_encode(&sk.sign(msg.as_bytes()).to_bytes()),
        }
    }

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[9u8; 32])
    }

    fn nonce(i: usize) -> String {
        crypto::b64_encode(&(i as u64).to_be_bytes())
    }

    async fn post_env(
        h: &TestHarness,
        env: &RevocationEnvelope,
    ) -> (StatusCode, serde_json::Value) {
        let app = test::init_service(build_app(h.state.clone())).await;
        let req = test::TestRequest::post()
            .uri("/v1/revocations")
            .set_json(env)
            .to_request();
        let resp = test::call_service(&app, req).await;
        let status = resp.status();
        (status, test::read_body_json(resp).await)
    }

    async fn get_list(h: &TestHarness, uri: &str) -> (StatusCode, serde_json::Value) {
        let app = test::init_service(build_app(h.state.clone())).await;
        let resp = test::call_service(&app, test::TestRequest::get().uri(uri).to_request()).await;
        let status = resp.status();
        (status, test::read_body_json(resp).await)
    }

    #[actix_web::test]
    async fn good_signature_is_accepted_and_served_verbatim() {
        let h = harness(Config::default());
        let env = signed(&key(), "env1", "dev1", 10, &nonce(1));
        let (status, body) = post_env(&h, &env).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body, serde_json::json!({"accepted": true}));
        assert_eq!(h.state.metrics.get(Counter::Revocations), 1);

        let (status, body) = get_list(&h, "/v1/revocations/env1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"revocations": [env]}));
        let (_, other) = get_list(&h, "/v1/revocations/env2").await;
        assert_eq!(other, serde_json::json!({"revocations": []}));
    }

    #[actix_web::test]
    async fn bad_or_tampered_signature_is_rejected() {
        let h = harness(Config::default());
        let good = signed(&key(), "env1", "dev1", 10, &nonce(1));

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
                operator_pub_b64: crypto::b64_encode(
                    SigningKey::from_bytes(&[3u8; 32])
                        .verifying_key()
                        .as_bytes(),
                ),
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
        for env in tampered {
            let (status, body) = post_env(&h, &env).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body, serde_json::json!({"error": "bad_signature"}));
        }
        assert_eq!(h.state.metrics.get(Counter::Revocations), 0);
        assert!(
            h.state
                .revocations
                .list("env1", None, None, h.state.now_ms())
                .is_empty()
        );
    }

    #[actix_web::test]
    async fn invalid_ids_and_nonce_are_validation_errors() {
        let h = harness(Config::default());
        let bad_id = signed(&key(), "env/1", "dev1", 10, &nonce(1));
        let (status, body) = post_env(&h, &bad_id).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_id");
        let bad_nonce = signed(&key(), "env1", "dev1", 10, "!!");
        let (status, body) = post_env(&h, &bad_nonce).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_nonce");
        let (status, body) = get_list(&h, "/v1/revocations/env%2F1").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_id");
    }

    #[actix_web::test]
    async fn replayed_nonce_conflicts_per_environment() {
        let h = harness(Config::default());
        let first = signed(&key(), "env1", "dev1", 10, &nonce(1));
        assert_eq!(post_env(&h, &first).await.0, StatusCode::ACCEPTED);
        let (status, body) = post_env(&h, &first).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, serde_json::json!({"error": "replay"}));
        let same_nonce_new_device = signed(&key(), "env1", "dev2", 11, &nonce(1));
        assert_eq!(
            post_env(&h, &same_nonce_new_device).await.0,
            StatusCode::CONFLICT
        );
        let other_env = signed(&key(), "env2", "dev1", 10, &nonce(1));
        assert_eq!(post_env(&h, &other_env).await.0, StatusCode::ACCEPTED);
        assert_eq!(h.state.metrics.get(Counter::Revocations), 2);
    }

    #[actix_web::test]
    async fn oldest_is_evicted_past_the_per_signer_bound() {
        let store = RevocationStore::new();
        let sk = key();
        for i in 0..=MAX_PER_SIGNER {
            store
                .insert(signed(&sk, "env1", "dev", i as u64, &nonce(i)), 1_000)
                .unwrap();
        }
        let all = store.list("env1", None, None, 1_000);
        assert_eq!(all.len(), MAX_PER_SIGNER);
        assert_eq!(all.first().unwrap().issued_at_ms, 1);
        assert_eq!(all.last().unwrap().issued_at_ms, MAX_PER_SIGNER as u64);
        assert_eq!(store.counts_by_environment(1_000)["env1"], MAX_PER_SIGNER);
    }

    #[actix_web::test]
    async fn replay_is_rejected_after_envelope_eviction_within_ttl() {
        let store = RevocationStore::new();
        let sk = key();
        for i in 0..=MAX_PER_SIGNER {
            store
                .insert(signed(&sk, "env1", "dev", i as u64, &nonce(i)), 1_000)
                .unwrap();
        }
        let evicted = signed(&sk, "env1", "dev", 0, &nonce(0));
        assert_eq!(
            store.insert(evicted.clone(), 2_000).unwrap_err(),
            ApiError::Conflict("replay")
        );
        let almost = 1_000 + REVOCATION_TTL_MS - 1;
        assert_eq!(
            store.insert(evicted.clone(), almost).unwrap_err(),
            ApiError::Conflict("replay")
        );
        store.insert(evicted, 1_000 + REVOCATION_TTL_MS).unwrap();
    }

    #[actix_web::test]
    async fn replay_table_full_rejects_with_capacity_instead_of_forgetting() {
        let store = RevocationStore::new();
        let sk = key();
        for i in 0..MAX_REPLAY_PER_SIGNER {
            store
                .insert(signed(&sk, "env1", "dev", i as u64, &nonce(i)), 1_000)
                .unwrap();
        }
        let next = MAX_REPLAY_PER_SIGNER;
        assert_eq!(
            store
                .insert(signed(&sk, "env1", "dev", 0, &nonce(next)), 1_000)
                .unwrap_err(),
            ApiError::Capacity
        );
        assert_eq!(
            store
                .insert(signed(&sk, "env1", "dev", 0, &nonce(0)), 1_000)
                .unwrap_err(),
            ApiError::Conflict("replay")
        );
        store
            .insert(
                signed(&sk, "env1", "dev", 0, &nonce(next)),
                1_000 + REVOCATION_TTL_MS,
            )
            .unwrap();
    }

    #[actix_web::test]
    async fn foreign_signer_flood_cannot_evict_the_genuine_signer() {
        let store = RevocationStore::new();
        let genuine = key();
        let genuine_env = signed(&genuine, "env1", "victim", 7, &nonce(0));
        store.insert(genuine_env.clone(), 1_000).unwrap();
        let attacker = SigningKey::from_bytes(&[4u8; 32]);
        for i in 0..(MAX_REPLAY_PER_SIGNER + 10) {
            let _ = store.insert(signed(&attacker, "env1", "dev", i as u64, &nonce(i)), 1_001);
        }
        let mine = store.list("env1", None, Some(&genuine_env.operator_pub_b64), 1_002);
        assert_eq!(mine, vec![genuine_env.clone()]);
        assert_eq!(
            store.insert(genuine_env, 1_002).unwrap_err(),
            ApiError::Conflict("replay")
        );
        let attacker_count = store.list("env1", None, None, 1_002).len() - 1;
        assert_eq!(attacker_count, MAX_PER_SIGNER);
    }

    #[actix_web::test]
    async fn signer_count_is_bounded_without_evicting_existing_signers() {
        let store = RevocationStore::new();
        let signers: Vec<SigningKey> = (0..=MAX_SIGNERS_PER_ENVIRONMENT as u8)
            .map(|i| SigningKey::from_bytes(&[100 + i; 32]))
            .collect();
        for (i, sk) in signers.iter().take(MAX_SIGNERS_PER_ENVIRONMENT).enumerate() {
            store
                .insert(signed(sk, "env1", "dev", i as u64, &nonce(i)), 1_000)
                .unwrap();
        }
        let newcomer = signers.last().unwrap();
        assert_eq!(
            store
                .insert(signed(newcomer, "env1", "dev", 99, &nonce(99)), 1_000)
                .unwrap_err(),
            ApiError::Capacity
        );
        assert_eq!(
            store.list("env1", None, None, 1_000).len(),
            MAX_SIGNERS_PER_ENVIRONMENT
        );
        store
            .insert(signed(&signers[0], "env1", "dev", 50, &nonce(50)), 1_000)
            .unwrap();
        store
            .insert(signed(newcomer, "env2", "dev", 99, &nonce(99)), 1_000)
            .unwrap();
        store
            .insert(
                signed(newcomer, "env1", "dev", 99, &nonce(99)),
                1_000 + REVOCATION_TTL_MS,
            )
            .unwrap();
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

    #[actix_web::test]
    async fn global_cap_rejects_without_evicting_or_creating_state() {
        let store = RevocationStore::new();
        let signers = MAX_REVOCATIONS_TOTAL / MAX_ENVIRONMENTS;
        for e in 0..MAX_ENVIRONMENTS {
            for s in 0..signers {
                store
                    .insert(raw(&format!("e{e}"), &format!("s{s}"), 1), 1_000)
                    .unwrap();
            }
        }
        assert_eq!(store.lock().totals.entries, MAX_REVOCATIONS_TOTAL);

        let newcomer = raw("e0", "s0", 2);
        assert_eq!(
            store.insert(newcomer.clone(), 1_001).unwrap_err(),
            ApiError::Capacity
        );
        assert_eq!(
            store.insert(raw("e0", "s0", 1), 1_001).unwrap_err(),
            ApiError::Conflict("replay")
        );
        assert_eq!(
            store.insert(raw("fresh", "s0", 1), 1_001).unwrap_err(),
            ApiError::Capacity
        );
        {
            let inner = store.lock();
            assert_eq!(inner.by_env.len(), MAX_ENVIRONMENTS);
            assert!(!inner.by_env.contains_key("fresh"));
            assert_eq!(inner.totals.entries, MAX_REVOCATIONS_TOTAL);
            assert_eq!(inner.totals.replay, MAX_REPLAY_TOTAL);
        }
        assert_eq!(store.list("e0", None, None, 1_001).len(), signers);

        store.insert(newcomer, 1_000 + REVOCATION_TTL_MS).unwrap();
        assert_eq!(store.lock().totals.entries, 1);
    }

    #[actix_web::test]
    async fn totals_track_eviction_and_expiry() {
        let store = RevocationStore::new();
        let sk = key();
        for i in 0..=MAX_PER_SIGNER {
            store
                .insert(signed(&sk, "env1", "dev", i as u64, &nonce(i)), 1_000)
                .unwrap();
        }
        let totals = store.lock().totals;
        assert_eq!(totals.entries, MAX_PER_SIGNER);
        assert_eq!(totals.replay, MAX_PER_SIGNER + 1);
        store.list("env1", None, None, 1_000 + REVOCATION_TTL_MS);
        let totals = store.lock().totals;
        assert_eq!((totals.entries, totals.replay), (0, 0));
    }

    #[actix_web::test]
    async fn post_is_rate_limited_per_ip_before_the_body_is_read() {
        let h = harness(Config::default());
        for i in 0..ratelimit::BUCKET_CAPACITY as usize {
            let env = signed(&key(), "env1", "dev1", i as u64, &nonce(i));
            assert_eq!(post_env(&h, &env).await.0, StatusCode::ACCEPTED);
        }
        let env = signed(&key(), "env1", "dev1", 99, &nonce(99));
        let app = test::init_service(build_app(h.state.clone())).await;
        let req = test::TestRequest::post()
            .uri("/v1/revocations")
            .set_json(&env)
            .to_request();
        let resp = test::call_service(&app, req).await;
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
        assert_eq!(post_env(&h, &env).await.0, StatusCode::ACCEPTED);
    }

    #[actix_web::test]
    async fn oversized_body_is_payload_too_large() {
        let h = harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let req = test::TestRequest::post()
            .uri("/v1/revocations")
            .set_payload(vec![b'x'; MAX_BODY_BYTES + 1])
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["error"], "payload_too_large");
    }

    #[actix_web::test]
    async fn operator_filter_returns_only_that_signer_and_validates_the_key() {
        let h = harness(Config::default());
        let a = key();
        let b = SigningKey::from_bytes(&[5u8; 32]);
        let env_a = signed(&a, "env1", "dev1", 20, &nonce(1));
        let env_b = signed(&b, "env1", "dev1", 10, &nonce(2));
        assert_eq!(post_env(&h, &env_a).await.0, StatusCode::ACCEPTED);
        assert_eq!(post_env(&h, &env_b).await.0, StatusCode::ACCEPTED);

        let (_, merged) = get_list(&h, "/v1/revocations/env1").await;
        assert_eq!(merged, serde_json::json!({"revocations": [env_b, env_a]}));
        let uri = format!(
            "/v1/revocations/env1?operator_pub_b64={}",
            env_a.operator_pub_b64
        );
        let (status, only_a) = get_list(&h, &uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(only_a, serde_json::json!({"revocations": [env_a]}));
        let unknown = format!(
            "/v1/revocations/env1?operator_pub_b64={}",
            crypto::b64_encode(&[8u8; 32])
        );
        let (status, none) = get_list(&h, &unknown).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(none, serde_json::json!({"revocations": []}));

        for bad in ["!!", &crypto::b64_encode(&[1u8; 31])] {
            let (status, body) =
                get_list(&h, &format!("/v1/revocations/env1?operator_pub_b64={bad}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "invalid_query");
        }
    }

    #[actix_web::test]
    async fn entries_expire_thirty_days_after_receipt() {
        let store = RevocationStore::new();
        let sk = key();
        store
            .insert(signed(&sk, "env1", "dev", 5, &nonce(1)), 1_000)
            .unwrap();
        let almost = 1_000 + REVOCATION_TTL_MS - 1;
        assert_eq!(store.list("env1", None, None, almost).len(), 1);
        assert_eq!(store.counts_by_environment(almost).len(), 1);
        let expired = 1_000 + REVOCATION_TTL_MS;
        assert!(store.counts_by_environment(expired).is_empty());
        assert!(store.list("env1", None, None, expired).is_empty());
        assert!(store.lock().by_env.is_empty());
        store
            .insert(signed(&sk, "env1", "dev", 5, &nonce(1)), expired)
            .unwrap();
    }

    #[actix_web::test]
    async fn global_sweep_drops_expired_environments_on_insert() {
        let store = RevocationStore::new();
        let sk = key();
        store
            .insert(signed(&sk, "old", "dev", 1, &nonce(1)), 1_000)
            .unwrap();
        let later = 1_000 + REVOCATION_TTL_MS + GLOBAL_SWEEP_INTERVAL_MS;
        store
            .insert(signed(&sk, "new", "dev", 2, &nonce(2)), later)
            .unwrap();
        let inner = store.lock();
        assert!(!inner.by_env.contains_key("old"));
        assert!(inner.by_env.contains_key("new"));
    }

    #[actix_web::test]
    async fn environment_count_is_bounded() {
        let store = RevocationStore::new();
        let sk = key();
        for i in 0..MAX_ENVIRONMENTS {
            store
                .insert(signed(&sk, &format!("e{i}"), "dev", 1, &nonce(1)), 1_000)
                .unwrap();
        }
        let err = store
            .insert(signed(&sk, "overflow", "dev", 1, &nonce(1)), 1_000)
            .unwrap_err();
        assert_eq!(err, ApiError::Capacity);
        store
            .insert(signed(&sk, "e0", "dev2", 2, &nonce(2)), 1_000)
            .unwrap();
        let later = 1_000 + REVOCATION_TTL_MS;
        store
            .insert(signed(&sk, "overflow", "dev", 1, &nonce(1)), later)
            .unwrap();
    }

    #[actix_web::test]
    async fn list_filters_by_since_and_sorts_by_issued_at() {
        let h = harness(Config::default());
        let sk = key();
        for (i, issued) in [30u64, 10, 20].into_iter().enumerate() {
            let env = signed(&sk, "env1", "dev1", issued, &nonce(i));
            assert_eq!(post_env(&h, &env).await.0, StatusCode::ACCEPTED);
        }
        let issued = |body: &serde_json::Value| -> Vec<u64> {
            body["revocations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["issued_at_ms"].as_u64().unwrap())
                .collect()
        };
        let (_, all) = get_list(&h, "/v1/revocations/env1").await;
        assert_eq!(issued(&all), [10, 20, 30]);
        let (_, since) = get_list(&h, "/v1/revocations/env1?since_ms=20").await;
        assert_eq!(issued(&since), [20, 30]);
        let (_, none) = get_list(&h, "/v1/revocations/env1?since_ms=31").await;
        assert!(issued(&none).is_empty());
        let (status, body) = get_list(&h, "/v1/revocations/env1?since_ms=abc").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_query");
    }

    #[actix_web::test]
    async fn expired_entries_are_not_served_after_clock_advance() {
        let h = harness(Config::default());
        let env = signed(&key(), "env1", "dev1", 10, &nonce(1));
        assert_eq!(post_env(&h, &env).await.0, StatusCode::ACCEPTED);
        h.clock.advance(REVOCATION_TTL_MS);
        let (_, body) = get_list(&h, "/v1/revocations/env1").await;
        assert_eq!(body, serde_json::json!({"revocations": []}));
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
            let (status, _) = post(&h, &format!("/v2/ns/{ns}/revocations"), &envelope).await;
            assert_eq!(status, StatusCode::CONFLICT);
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
            let (_, body) = get_list(&h, "/v1/revocations/env-a").await;
            assert_eq!(
                body,
                serde_json::json!({"revocations": []}),
                "v1 never sees v2 state"
            );
        }

        #[actix_web::test]
        async fn legacy_v1_post_is_invisible_to_v2() {
            let h = harness(Config::default());
            let (env, op) = keys();
            let ns = ns_of(&env);
            post(
                &h,
                &format!("/v2/ns/{ns}/signers"),
                &enrollment(&env, &ns, &op, 1),
            )
            .await;
            let v1 = signed(&op, "env-a", "dev-1", 10, &nonce(2));
            assert_eq!(post_env(&h, &v1).await.0, StatusCode::ACCEPTED);
            let (_, body) = get_list(&h, &format!("/v2/ns/{ns}/revocations")).await;
            assert_eq!(body, serde_json::json!({"revocations": []}));
            let (status, _) = post(&h, &format!("/v2/ns/{ns}/revocations"), &v1).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "a v1 signature is not a v2 signature"
            );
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
            for i in 0..MAX_SIGNERS_PER_ENVIRONMENT {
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
            enroll_idle(&store, MAX_ENVIRONMENTS);
            assert_eq!(idle_len(&store), MAX_ENVIRONMENTS);

            // Re-enrolling the oldest namespace makes it the most recently active.
            let later = NOW + MAX_ENVIRONMENTS as u64;
            store.enroll(src(), &ns_n(0), "op", later, later).unwrap();
            store
                .enroll(src(), "f".repeat(64).as_str(), "op", later + 1, later + 1)
                .unwrap();
            assert_eq!(store.namespace_count(), MAX_ENVIRONMENTS);
            assert_eq!(idle_len(&store), MAX_ENVIRONMENTS);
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
            for i in 0..MAX_ENVIRONMENTS {
                store.enroll(src(), &ns_n(i), "op", NOW + 1, NOW).unwrap();
                store.insert_ns(&ns_n(i), raw("e", "op", i), NOW).unwrap();
            }
            assert_eq!(idle_len(&store), 0);
            let newcomer = "f".repeat(64);
            assert_eq!(
                store.enroll(src(), &newcomer, "op", NOW + 1, NOW),
                Err(ApiError::Capacity.into())
            );
            assert_eq!(store.namespace_count(), MAX_ENVIRONMENTS);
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
            assert_eq!(store.namespace_count(), MAX_ENVIRONMENTS);
            assert_eq!(idle_len(&store), MAX_ENVIRONMENTS);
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
            for i in 0..MAX_ENVIRONMENTS {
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
            assert_eq!(store.namespace_count(), MAX_ENVIRONMENTS);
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
            for i in 1..MAX_ENVIRONMENTS {
                let at = NOW + i as u64;
                store.enroll(src(), &ns_n(i), "op", at, at).unwrap();
            }
            let later = NOW + 1 + MAX_ENVIRONMENTS as u64;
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
                for o in 0..MAX_SIGNERS_PER_ENVIRONMENT {
                    store
                        .enroll(src(), &ns, &format!("op{o}"), NOW + o as u64 + 1, NOW)
                        .unwrap();
                }
                for o in 0..MAX_SIGNERS_PER_ENVIRONMENT {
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
            assert!(log.push(raw("e", "op", 9_000), 1_000));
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
            let store = RevocationStore::new();
            let sk = key();
            store
                .insert(signed(&sk, "env1", "dev", 1, &nonce(1)), 2_000)
                .unwrap();
            store
                .insert(signed(&sk, "env1", "dev", 2, &nonce(2)), 1_000)
                .unwrap();
            let listed = store.list("env1", None, None, 1_000 + REVOCATION_TTL_MS);
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].issued_at_ms, 1);
            assert_eq!(store.lock().totals.entries, 1);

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
                    assert!(store.ns.try_lock().is_err(), "v2 lock is held");
                    NOW
                })
                .unwrap();
            store
                .insert_now(raw("e", "op", 1), || {
                    assert!(store.inner.try_lock().is_err(), "v1 lock is held");
                    NOW
                })
                .unwrap();
        }

        #[::core::prelude::v1::test]
        fn v1_signer_logs_shrink_and_empty_logs_are_dropped() {
            let store = open_store();
            let sk = key();
            let last = MAX_REPLAY_PER_SIGNER - 1;
            for i in 0..last {
                store
                    .insert(signed(&sk, "env1", "dev", i as u64, &nonce(i)), 1_000)
                    .unwrap();
            }
            let late = 1_000 + REVOCATION_TTL_MS - 1;
            store
                .insert(signed(&sk, "env1", "dev", 1, &nonce(last)), late)
                .unwrap();
            store.list("env1", None, None, 1_000 + REVOCATION_TTL_MS);
            {
                let inner = store.lock();
                let log = inner.by_env["env1"].signers.values().next().unwrap();
                assert_eq!(log.replay.len(), 1);
                assert!(log.replay.capacity() < MAX_REPLAY_PER_SIGNER / 4);
                assert!(log.entries.capacity() < MAX_PER_SIGNER / 4);
            }
            store.list("env1", None, None, late + REVOCATION_TTL_MS);
            assert!(store.lock().by_env.is_empty());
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
