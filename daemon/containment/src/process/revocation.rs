//! Process-effects worker: sole consumer of `lease_revocation`, `kill_process` and `lease_scope`, woken by
//! `process_effects_notify`. It makes lease scopes, removes a revoked lease's scope (`cgroup.kill` → unpopulated →
//! `rmdir`), observes rosters and best-effort SIGKILLs live identities through pidfds, written ahead. A fence auto-releases
//! only when its covered scope is proven removed (hook H7); any other fence whose local identities are all proven gone
//! parks in REVOKING for the Owner's `ForceRelease{confirm_quiesced}` at the current fence: without a covering scope no
//! `/proc` observation rules out a fork race.

use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::cgroup::{self, Removal, ScopeFence, ScopeFs};
use super::{
    ProcessHost, SignalOutcome, drop_lease, fenced_lease, holder_processes, is_revoking,
    ownership_revision,
};
use crate::error::{Rejection, issue};
pub use crate::outbox::{KIND_KILL_PROCESS, KIND_LEASE_REVOCATION, is_process_effect_kind};
use crate::state::{DaemonState, LeaseScopeState, ref_id};
use crate::storage::{Tx, blob_payload};

/// Tags an Owner confirm of a fence rearmed beside unreadable rows, on its receipt and its ledger outcome.
pub const DEGRADED_UNREADABLE_ROSTER: &str = "degraded:unreadable_roster";

#[doc(hidden)]
pub const RETRY_BASE: Duration = Duration::from_millis(250);
#[doc(hidden)]
pub const RETRY_CAP: Duration = Duration::from_secs(30);
/// New identities one roster may take; a fence that could not bind one stays unproven.
pub const MAX_ROSTER: usize = 1024;

/// One process a roster must prove gone; every field is part of its proof key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub process_ref: String,
    pub environment_id: String,
    pub pid: u32,
    pub start_identity: String,
}

impl Identity {
    fn registered(process: &v1::OwnedProcess) -> Self {
        Self {
            process_ref: ref_id(&process.r#ref),
            environment_id: process.environment_id.clone(),
            pid: process.pid,
            start_identity: process.start_identity.clone(),
        }
    }
}

/// Per-identity state; the number is the attempt that observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Bound,
    /// Verified running (a zombie included); a SIGKILL was written ahead and sent.
    Alive(u64),
    /// Its pid is held by no task, or by another start identity.
    Exited(u64),
    Unknown(u64),
}

/// Provenance of an observation: the holder's ownership revision (it moves on every lane reassignment, so A→B→A
/// never matches), the lease fence and the attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub ownership_revision: u64,
    pub fence: u64,
    pub attempt: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub identity: Identity,
    pub phase: Phase,
    /// Written in the same persist as `phase`; reset with it when the observation is discarded.
    #[serde(deserialize_with = "Option::deserialize")]
    pub observed: Option<Observed>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Roster(pub Vec<Member>);

impl Roster {
    /// Adds `identity` as `Bound`; `false` only when it is new and the roster is full.
    fn bind(&mut self, identity: Identity) -> bool {
        if self.0.iter().any(|member| member.identity == identity) {
            return true;
        }
        if self.0.len() >= MAX_ROSTER {
            return false;
        }
        self.0.push(Member {
            identity,
            phase: Phase::Bound,
            observed: None,
        });
        true
    }

    #[doc(hidden)]
    pub fn bind_registered(&mut self, processes: &[v1::OwnedProcess]) -> bool {
        let mut bound = true;
        for process in processes {
            bound &= self.bind(Identity::registered(process));
        }
        bound
    }
}

fn local<'a>(fence: &'a Fence, env: &'a str) -> impl Iterator<Item = &'a Member> {
    fence
        .roster
        .0
        .iter()
        .filter(move |member| member.identity.environment_id == env)
}

/// Some local identity is not proven gone, so the attempt retries. Remote and unbound (overflow) identities are
/// never observable here: they are the Owner's attestation (D-11), so they park rather than retry forever.
pub fn unproven(fence: &Fence, env: &str) -> bool {
    local(fence, env).any(|member| !matches!(member.phase, Phase::Exited(_)))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Revocation,
    Kill,
}

/// One intent: a lease fence, or a kill of exactly its roster.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fence {
    #[serde(skip)]
    pub kind: Kind,
    /// A revocation's lease; empty on a kill.
    pub lease_id: String,
    pub fence: u64,
    pub holder_id: String,
    /// Written by `conclude` when this exact attempt parked; every attempt bump clears it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub parked: Option<Observed>,
    pub attempt: u64,
    /// A retry waiting for the backoff timer (a fresh or re-armed attempt runs on notification).
    pub backoff: bool,
    pub overflow: bool,
    /// Rearmed beside rows it could not read (their bytes are kept): the Owner's confirm is tagged
    /// `degraded:unreadable_roster`.
    pub degraded: bool,
    /// The decide a direct kill came from (see `process::command_id`); part of its effect key, so each accepted
    /// command runs once.
    pub command_id: String,
    /// The lease's scope as the bump tx withdrew it; `None` (unscoped) never auto-releases.
    #[serde(deserialize_with = "Option::deserialize")]
    pub scope: Option<ScopeFence>,
    pub roster: Roster,
}

impl Fence {
    pub(crate) fn revocation(
        lease: &v1::Lease,
        lease_id: &str,
        processes: &[v1::OwnedProcess],
        scope: Option<ScopeFence>,
    ) -> Self {
        let mut roster = Roster::default();
        let overflow = !roster.bind_registered(processes);
        Self {
            lease_id: lease_id.to_owned(),
            fence: lease.fence,
            holder_id: lease.holder_id.clone(),
            overflow,
            scope,
            roster,
            ..Self::default()
        }
    }

    pub(crate) fn kill(process: &v1::OwnedProcess, command_id: &str) -> Self {
        let mut roster = Roster::default();
        roster.bind(Identity::registered(process));
        Self {
            kind: Kind::Kill,
            command_id: command_id.to_owned(),
            roster,
            ..Self::default()
        }
    }

    #[doc(hidden)]
    pub fn is_lease(&self) -> bool {
        self.kind == Kind::Revocation
    }

    fn target(&self) -> (&'static str, String) {
        if self.is_lease() {
            ("leases", self.lease_id.clone())
        } else {
            ("processes", self.roster.0[0].identity.process_ref.clone())
        }
    }

    pub fn intent_key(&self) -> String {
        if self.is_lease() {
            return revocation_key(&self.lease_id, self.fence);
        }
        let requested = &self.roster.0[0].identity;
        let (process_ref, pid) = (&requested.process_ref, requested.pid);
        let start = &requested.start_identity;
        format!("kill:{process_ref}:{pid}:{start}#{}", self.command_id)
    }
}

fn revocation_key(lease_id: &str, fence: u64) -> String {
    format!("{KIND_LEASE_REVOCATION}:{lease_id}:{fence}")
}

fn kind_name(fence: &Fence) -> &'static str {
    match fence.kind {
        Kind::Revocation => KIND_LEASE_REVOCATION,
        Kind::Kill => KIND_KILL_PROCESS,
    }
}

/// Stages the intent; the commit inserts it (or keeps an existing row) and wakes the worker.
pub(crate) fn enqueue(tx: &mut Tx, fence: &Fence) {
    let body = serde_json::to_vec(fence).unwrap_or_default();
    let (target_kind, target_id) = fence.target();
    tx.enqueue(
        fence.intent_key(),
        kind_name(fence),
        (target_kind, &target_id),
        body,
    );
}

/// Decodes exactly what [`enqueue`] and [`persist`] write; an incomplete or foreign payload is `None`, never defaulted.
pub fn decode(kind: &str, body: &[u8]) -> Option<Fence> {
    let kind = match kind {
        KIND_LEASE_REVOCATION => Kind::Revocation,
        KIND_KILL_PROCESS => Kind::Kill,
        _ => return None,
    };
    let fence = Fence {
        kind,
        ..serde_json::from_slice(body).ok()?
    };
    let valid = match kind {
        Kind::Revocation => !fence.lease_id.is_empty(),
        Kind::Kill => {
            fence.lease_id.is_empty() && !fence.command_id.is_empty() && fence.roster.0.len() == 1
        }
    };
    valid.then_some(fence)
}

/// Signals exactly `(pid, start_identity)` or nothing; implementations must never signal by bare pid or PGID.
pub trait ProcessSignaler: Send + Sync {
    fn kill(&self, pid: u32, start_identity: &str) -> SignalOutcome;
}

/// SIGKILL through `process::signal_verified` (pidfd-bound identity).
#[derive(Debug, Default, Clone, Copy)]
pub struct PidfdKill;

impl ProcessSignaler for PidfdKill {
    #[cfg(unix)]
    fn kill(&self, pid: u32, start_identity: &str) -> SignalOutcome {
        super::signal_verified(pid, start_identity, rustix::process::Signal::KILL)
    }

    #[cfg(not(unix))]
    fn kill(&self, _pid: u32, _start_identity: &str) -> SignalOutcome {
        SignalOutcome::Failed("identity-bound signalling needs Linux pidfds".to_owned())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DrainReport {
    pub processed: usize,
    /// Retry attempts (revocation or kill) left pending for the backoff timer.
    pub retries_pending: usize,
}

#[doc(hidden)]
pub struct PendingEffect {
    #[doc(hidden)]
    pub key: String,
    #[doc(hidden)]
    pub kind: String,
    #[doc(hidden)]
    pub target_id: String,
    #[doc(hidden)]
    pub payload: Option<Vec<u8>>,
}

/// The host seams one drain pass acts through.
#[derive(Clone, Copy)]
pub struct Effects<'a> {
    pub host: &'a dyn ProcessHost,
    pub signaler: &'a dyn ProcessSignaler,
    pub scopes: &'a Arc<dyn ScopeFs>,
}

/// Claims the intent and its `effect_ledger` row and returns its current payload (`Some(None)` when it is not a
/// BLOB); `None` if it was settled meanwhile. A crashed claim is reclaimed.
#[doc(hidden)]
pub fn claim(
    tx: &mut Tx,
    key: &str,
    target_kind: &str,
    target_id: &str,
) -> Result<Option<Option<Vec<u8>>>, Rejection> {
    let row: Option<(i64, Option<Vec<u8>>)> = tx
        .sql
        .query_row(
            "SELECT claim_generation, payload FROM outbox WHERE intent_key = ?1 AND state IN ('pending', 'claimed')",
            params![key],
            |row| Ok((row.get(0)?, blob_payload(row, 1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let Some((generation, payload)) = row else {
        return Ok(None);
    };
    let next = generation.max(0) + 1;
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = ?2 WHERE intent_key = ?1",
            params![key, next],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.sql
        .execute(
            "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor)
             VALUES (?1, '', ?2, ?3, ?4, 'claimed', ?5)
             ON CONFLICT (effect_key) DO UPDATE SET claim_generation = excluded.claim_generation, state = 'claimed'",
            params![key, target_kind, target_id, next, tx.next_cursor as i64],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(Some(payload))
}

/// Settles the ledger row with its observation (the durable ack) and retires the outbox intent.
#[doc(hidden)]
pub fn settle_effect(
    tx: &mut Tx,
    key: &str,
    target_kind: &str,
    target_id: &str,
    outcome: &str,
) -> Result<(), Rejection> {
    let cursor = tx.next_cursor as i64;
    let observation = format!("{outcome}@{cursor}");
    tx.sql
        .execute(
            "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, outcome, settled_observation_id, claimed_cursor, settled_cursor)
             VALUES (?1, '', ?2, ?3, 1, 'settled', ?4, ?5, ?6, ?6)
             ON CONFLICT (effect_key) DO UPDATE SET state = 'settled', outcome = excluded.outcome,
               settled_observation_id = excluded.settled_observation_id, settled_cursor = excluded.settled_cursor
             WHERE effect_ledger.state = 'claimed'",
            params![key, target_kind, target_id, outcome, observation, cursor],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.sql
        .execute(
            "INSERT OR IGNORE INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor)
             VALUES (?1, ?2, ?3, 0, 0, ?4)",
            params![key, observation, outcome, cursor],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    set_state(tx, key, "done")
}

fn set_state(tx: &mut Tx, key: &str, state: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = ?2 WHERE intent_key = ?1",
            params![key, state],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(())
}

/// Rewrites the claimed intent's payload with `fence`: the durable roster a reclaim resumes from.
#[doc(hidden)]
pub fn persist(tx: &mut Tx, key: &str, fence: &Fence) -> Result<(), Rejection> {
    let body = serde_json::to_vec(fence).map_err(|_| issue(IssueCode::Unsupported))?;
    tx.sql
        .execute(
            "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
            params![key, body],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(())
}

/// Puts the same row back to pending with the next attempt, so a fence keeps one row for its whole life.
fn requeue(tx: &mut Tx, key: &str, mut fence: Fence, backoff: bool) -> Result<bool, Rejection> {
    fence.attempt += 1;
    fence.backoff = backoff;
    fence.parked = None;
    persist(tx, key, &fence)?;
    set_state(tx, key, "pending")?;
    Ok(true)
}

fn still_revoking(tx: &Tx, fence: &Fence) -> bool {
    revoking_at(tx.state(), fence)
}

fn revoking_at(state: &DaemonState, fence: &Fence) -> bool {
    state
        .get::<v1::Lease>(&fence.lease_id)
        .is_some_and(|lease| lease.fence == fence.fence && is_revoking(lease))
}

/// The recorded parent of the fence's still-present scope, while the lease is REVOKING at this fence.
#[doc(hidden)]
pub fn removable_scope(state: &DaemonState, fence: &Fence) -> Option<crate::state::ScopeParent> {
    let pin = fence.scope.as_ref()?;
    let scope = state.internal.lease_scopes.get(&fence.lease_id)?;
    let live = scope.scope_id == pin.scope_id && scope.state == LeaseScopeState::Withdrawn;
    (live && revoking_at(state, fence))
        .then(|| scope.parent.clone())
        .flatten()
}

/// Settles `key` as superseded when its lease fence moved on; `true` if it did.
#[doc(hidden)]
pub fn superseded(tx: &mut Tx, key: &str, fence: &Fence) -> Result<bool, Rejection> {
    if !fence.is_lease() || still_revoking(tx, fence) {
        return Ok(false);
    }
    let (target_kind, target_id) = fence.target();
    settle_effect(tx, key, target_kind, &target_id, "superseded")?;
    Ok(true)
}

/// Records the attempt. A direct kill retires after this one attempt with `kill_outcome`; a lease fence records a
/// proven scope removal, retries while unproven, auto-releases when [`auto_releasable`], and otherwise parks for the
/// Owner.
#[doc(hidden)]
pub fn conclude(
    tx: &mut Tx,
    key: &str,
    mut fence: Fence,
    observed_revision: u64,
    env: &str,
    kill_outcome: &str,
    removal: Option<Removal>,
) -> Result<bool, Rejection> {
    if superseded(tx, key, &fence)? {
        return Ok(false);
    }
    if !fence.is_lease() {
        persist(tx, key, &fence)?;
        let (target_kind, target_id) = fence.target();
        settle_effect(tx, key, target_kind, &target_id, kill_outcome)?;
        return Ok(false);
    }
    if removal == Some(Removal::Gone)
        && let Some(pin) = &fence.scope
        && let Some(scope) = tx.internal().lease_scopes.get_mut(&fence.lease_id)
        && scope.scope_id == pin.scope_id
    {
        scope.state = LeaseScopeState::Removed;
    }
    // Registrations committed since this attempt's read join as Bound, so they force another attempt.
    fence.overflow |= !fence
        .roster
        .bind_registered(&holder_processes(tx.state(), &fence.holder_id));
    if ownership_revision(tx.state(), &fence.holder_id) != observed_revision {
        // The lane was reassigned mid-attempt: discard every phase and re-observe.
        for member in &mut fence.roster.0 {
            member.phase = Phase::Bound;
            member.observed = None;
        }
        return requeue(tx, key, fence, false);
    }
    if unproven(&fence, env) || matches!(removal, Some(Removal::Failed(_))) {
        return requeue(tx, key, fence, true);
    }
    if auto_releasable(tx, &fence, observed_revision, env)? {
        persist(tx, key, &fence)?;
        settle_revocation(tx, &fence.lease_id, fence.fence)?;
        retire_rows(tx, &fence.lease_id)?;
        settle_effect(tx, key, "leases", &fence.lease_id, "auto_released")?;
        return Ok(false);
    }
    fence.parked = Some(Observed {
        ownership_revision: observed_revision,
        fence: fence.fence,
        attempt: fence.attempt,
    });
    persist(tx, key, &fence)?;
    // The claimed ledger row awaits the Owner's ForceRelease{confirm_quiesced} (hook H7 automates it).
    set_state(tx, key, "done")?;
    Ok(false)
}

/// Auto-release (H7): the scope was Delegated (made under a recorded parent), covered, and is proven Removed; the
/// grant's coverage proof still holds (`cgroup::coverage_holds`); the payload pins it at the lease's current fence and
/// ownership revision; every roster identity, current registrations included, is local, proven gone by this attempt
/// and was admitted into the scope as that exact identity; no launch authorization is unresolved (each reservation
/// was admitted or proven reverted); and no row of the lease is unreadable.
fn auto_releasable(
    tx: &Tx,
    fence: &Fence,
    observed_revision: u64,
    env: &str,
) -> Result<bool, Rejection> {
    let Some(pin) = &fence.scope else {
        return Ok(false);
    };
    let Some(scope) = tx.internal_ref().lease_scopes.get(&fence.lease_id) else {
        return Ok(false);
    };
    let scoped = scope.scope_id == pin.scope_id
        && scope.parent.is_some()
        && cgroup::coverage_holds(tx.state(), &fence.lease_id)
        && scope.state == LeaseScopeState::Removed
        && scope.reservations.is_empty()
        && pin.ownership_revision == observed_revision
        && still_revoking(tx, fence);
    let proven = !fence.overflow
        && !fence.degraded
        && fence.roster.0.iter().all(|member| {
            let id = &member.identity;
            id.environment_id == env
                && scope
                    .members
                    .contains(&cgroup::member_key(id.pid, &id.start_identity))
                && member.phase == Phase::Exited(fence.attempt)
                && member.observed.as_ref().is_some_and(|seen| {
                    seen.fence == fence.fence && seen.ownership_revision == observed_revision
                })
        });
    if !(scoped && proven) {
        return Ok(false);
    }
    let (_, unreadable) = revocation_attempts(tx, &fence.lease_id, fence.fence)?;
    Ok(!unreadable)
}

/// Retires every open revocation row of the lease once it is released.
fn retire_rows(tx: &mut Tx, lease_id: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE kind = ?1 AND target_id = ?2 AND state != 'done'",
            params![KIND_LEASE_REVOCATION, lease_id],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(())
}

/// Removes a REVOKING lease at `fence` and promotes waiters with their phase and plan node; reached from the Owner's
/// confirm or a proven scope removal.
pub fn settle_revocation(tx: &mut Tx, lease_id: &str, fence: u64) -> Result<(), Rejection> {
    let lease = fenced_lease(tx, lease_id, fence)?;
    if !is_revoking(&lease) {
        return Err(issue(IssueCode::GateBlocked));
    }
    drop_lease(tx, &lease);
    cgroup::settle(tx, lease_id);
    Ok(())
}

struct Attempt {
    key: String,
    live: bool,
    fence: Fence,
}

/// Every revocation row of `lease_id` with its state and decoded payload (`None` when unreadable).
fn revocation_rows(
    tx: &Tx,
    lease_id: &str,
) -> Result<Vec<(String, bool, Option<Fence>)>, Rejection> {
    let rows: Vec<(String, String, Option<Vec<u8>>)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, state, payload FROM outbox WHERE kind = ?1 AND target_id = ?2",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        stmt.query_map(params![KIND_LEASE_REVOCATION, lease_id], |row| {
            Ok((row.get(0)?, row.get(1)?, blob_payload(row, 2)?))
        })
        .and_then(Iterator::collect)
        .map_err(|_| issue(IssueCode::Unsupported))?
    };
    Ok(rows
        .into_iter()
        .map(|(key, state, body)| {
            let decoded = body.and_then(|body| decode(KIND_LEASE_REVOCATION, &body));
            (key, state != "done", decoded)
        })
        .collect())
}

/// Every readable revocation row of `lease_id` at `fence`, and whether any row of the lease is unreadable.
fn revocation_attempts(
    tx: &Tx,
    lease_id: &str,
    fence: u64,
) -> Result<(Vec<Attempt>, bool), Rejection> {
    let mut attempts = Vec::new();
    let mut unreadable = false;
    for (key, live, decoded) in revocation_rows(tx, lease_id)? {
        let Some(decoded) = decoded else {
            unreadable = true;
            continue;
        };
        if decoded.lease_id == lease_id && decoded.fence == fence {
            attempts.push(Attempt {
                key,
                live,
                fence: decoded,
            });
        }
    }
    Ok((attempts, unreadable))
}

/// The highest attempt by its numeric field, never by key text or cursor.
fn latest(attempts: &[Attempt]) -> Option<&Attempt> {
    attempts.iter().max_by_key(|attempt| attempt.fence.attempt)
}

/// Owner attestation (D-11): the latest attempt must have parked under the current ownership revision and fence, and
/// every local identity in it, current registrations included, must be proven gone by that very observation. Remote
/// and unbound identities are what the Owner attests. An unreadable row blocks until a rearm acknowledges it by
/// marking the fence degraded; `true` when the confirm attests such a degraded fence.
pub(crate) fn confirm_quiesced(tx: &mut Tx, lease: &v1::Lease) -> Result<bool, Rejection> {
    if !is_revoking(lease) {
        return Err(issue(IssueCode::GateBlocked));
    }
    let lease_id = ref_id(&lease.r#ref);
    let (attempts, unreadable) = revocation_attempts(tx, &lease_id, lease.fence)?;
    let latest = latest(&attempts).ok_or_else(|| issue(IssueCode::GateBlocked))?;
    let mut fence = latest.fence.clone();
    if unreadable && !fence.degraded {
        return Err(issue(IssueCode::GateBlocked));
    }
    let current = Observed {
        ownership_revision: ownership_revision(tx.state(), &lease.holder_id),
        fence: lease.fence,
        attempt: fence.attempt,
    };
    if fence.holder_id != lease.holder_id || fence.parked.as_ref() != Some(&current) {
        return Err(issue(IssueCode::GateBlocked));
    }
    // A registration the roster could not bind is unobservable here, like a remote one.
    fence
        .roster
        .bind_registered(&holder_processes(tx.state(), &lease.holder_id));
    let proven = |member: &Member| {
        matches!(member.phase, Phase::Exited(_)) && member.observed.as_ref() == Some(&current)
    };
    if !local(&fence, tx.env).all(proven) {
        return Err(issue(IssueCode::GateBlocked));
    }
    settle_revocation(tx, &lease_id, lease.fence)?;
    retire_rows(tx, &lease_id)?;
    let ledger_state = |key: &str| -> Result<Option<String>, Rejection> {
        tx.sql
            .query_row(
                "SELECT state FROM effect_ledger WHERE effect_key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| issue(IssueCode::Unsupported))
    };
    let mut open = Vec::new();
    for attempt in &attempts {
        if ledger_state(&attempt.key)?.as_deref() == Some("claimed") {
            open.push(attempt.key.clone());
        }
    }
    if open.is_empty() {
        let base = revocation_key(&lease_id, lease.fence);
        let ack = if ledger_state(&base)?.is_some() {
            format!("{base}:operator")
        } else {
            base
        };
        open.push(ack);
    }
    let outcome = if fence.degraded {
        format!("operator_quiesced:{DEGRADED_UNREADABLE_ROSTER}")
    } else {
        "operator_quiesced".to_owned()
    };
    for key in open {
        settle_effect(tx, &key, "leases", &lease_id, &outcome)?;
    }
    Ok(fence.degraded)
}

/// Re-arms a parked revocation (no attempt pending or claimed) so it re-observes under the current owner: the Owner's
/// way out after a rejected confirm. It also recovers a fence whose rows are missing or unreadable: every identity a
/// readable row at this fence captured carries over with the current registrations. Unreadable bytes are kept, never
/// overwritten, and mark the fence degraded: whatever they captured is unknown, so the Owner's confirm says so.
pub(crate) fn rearm_revocation(tx: &mut Tx, lease: &v1::Lease) -> Result<bool, Rejection> {
    let lease_id = ref_id(&lease.r#ref);
    let mut readable = Vec::new();
    let mut unreadable = Vec::new();
    for (key, live, decoded) in revocation_rows(tx, &lease_id)? {
        match decoded {
            Some(fence) if fence.lease_id == lease_id && fence.fence == lease.fence => {
                readable.push(Attempt { key, live, fence });
            }
            Some(_) => {}
            None => unreadable.push(key),
        }
    }
    if readable.iter().any(|attempt| attempt.live) {
        return Ok(false);
    }
    // Rebuilt from the lease, so a recovered fence re-observes every identity from Bound.
    let mut fence = Fence::revocation(
        lease,
        &lease_id,
        &holder_processes(tx.state(), &lease.holder_id),
        latest(&readable).and_then(|latest| latest.fence.scope.clone()),
    );
    fence.attempt = latest(&readable).map_or(0, |latest| latest.fence.attempt);
    for attempt in &readable {
        fence.overflow |= attempt.fence.overflow;
        for member in &attempt.fence.roster.0 {
            fence.overflow |= !fence.roster.bind(member.identity.clone());
        }
    }
    fence.degraded =
        !unreadable.is_empty() || readable.iter().any(|attempt| attempt.fence.degraded);
    let base = revocation_key(&lease_id, lease.fence);
    let key = (0..)
        .map(|n| match n {
            0 => base.clone(),
            n => format!("{base}:recovered:{n}"),
        })
        .find(|key| !unreadable.contains(key))
        .unwrap_or(base);
    requeue(tx, &key, fence.clone(), false)?;
    fence.attempt += 1;
    // Inserts the row when it is missing; for an existing one it only makes this commit wake the worker.
    let body = serde_json::to_vec(&fence).map_err(|_| issue(IssueCode::Unsupported))?;
    tx.enqueue(key, KIND_LEASE_REVOCATION, ("leases", &lease_id), body);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENV: &str = "env-local";

    fn id(process_ref: &str, pid: u32, start: u64) -> Identity {
        Identity {
            process_ref: process_ref.into(),
            environment_id: ENV.into(),
            pid,
            start_identity: format!("procfs:{start}"),
        }
    }

    fn member(identity: Identity, phase: Phase) -> Member {
        Member {
            identity,
            phase,
            observed: None,
        }
    }

    fn fence(members: Vec<Member>) -> Fence {
        Fence {
            roster: Roster(members),
            ..Fence::default()
        }
    }

    #[test]
    fn only_a_local_identity_not_proven_gone_retries() {
        let gone = member(id("p", 1, 1), Phase::Exited(1));
        assert!(!unproven(&fence(vec![gone.clone()]), ENV));
        for phase in [Phase::Bound, Phase::Alive(1), Phase::Unknown(1)] {
            let local = fence(vec![gone.clone(), member(id("p", 2, 2), phase)]);
            assert!(unproven(&local, ENV), "{phase:?}");
            let mut remote = member(id("p", 2, 2), phase);
            remote.identity.environment_id = "env-studio".into();
            assert!(!unproven(&fence(vec![gone.clone(), remote]), ENV));
        }
        let mut overflow = fence(vec![gone]);
        overflow.overflow = true;
        assert!(!unproven(&overflow, ENV), "overflow parks for the Owner");
        assert!(!unproven(&fence(Vec::new()), ENV));
    }

    #[test]
    fn the_roster_cap_counts_only_new_identities() {
        let mut roster = Roster::default();
        for pid in 0..u32::try_from(MAX_ROSTER).expect("cap fits") {
            assert!(roster.bind(id("p", pid, 1)));
        }
        assert!(
            roster.bind(id("p", 0, 1)),
            "a known identity binds at the cap"
        );
        assert!(!roster.bind(id("p", 0, 2)), "a new one does not");
        assert_eq!(roster.0.len(), MAX_ROSTER);
    }

    #[test]
    fn the_latest_attempt_is_numeric_not_lexical() {
        let attempt = |n: u64| Attempt {
            key: format!("lease_revocation:l:3:{n}"),
            live: false,
            fence: Fence {
                lease_id: "l".into(),
                fence: 3,
                attempt: n,
                ..Fence::default()
            },
        };
        let attempts = vec![attempt(10), attempt(9), attempt(2)];
        assert_eq!(latest(&attempts).map(|a| a.fence.attempt), Some(10));
    }

    #[test]
    fn fence_payloads_round_trip_and_an_incomplete_or_foreign_one_is_refused() {
        let observed = Observed {
            ownership_revision: 2,
            fence: 4,
            attempt: 10,
        };
        let revocation = Fence {
            lease_id: "l".into(),
            fence: 4,
            holder_id: "h".into(),
            attempt: 10,
            backoff: true,
            parked: Some(observed.clone()),
            roster: Roster(vec![Member {
                observed: Some(observed),
                ..member(id("p", 7, 70), Phase::Exited(10))
            }]),
            ..Fence::default()
        };
        let kill = Fence {
            kind: Kind::Kill,
            command_id: "c".into(),
            ..fence(vec![member(id("p", 5, 50), Phase::Bound)])
        };
        for current in [revocation.clone(), kill.clone()] {
            let kind = kind_name(&current);
            let encoded = serde_json::to_value(&current).expect("encode");
            let read = |body: &serde_json::Value| decode(kind, body.to_string().as_bytes());
            assert_eq!(read(&encoded), Some(current));
            let missing = |pointer: &str| {
                let target = encoded.pointer(pointer).and_then(|v| v.as_object());
                for key in target.expect("object").keys() {
                    let mut body = encoded.clone();
                    let object = body.pointer_mut(pointer).and_then(|v| v.as_object_mut());
                    object.expect("object").remove(key);
                    assert!(read(&body).is_none(), "{kind} without {pointer}/{key}");
                }
            };
            missing("");
            missing("/roster/0");
            missing("/roster/0/identity");
            for phase in ["Signaling", "Signaled", "Quiescent", "Orphaned"] {
                let mut body = encoded.clone();
                body["roster"][0]["phase"] = serde_json::json!({ phase: 2 });
                assert!(read(&body).is_none(), "{kind} in phase {phase}");
            }
            assert!(decode(kind, b"\x00garbage").is_none());
            assert!(decode(kind, b"{}").is_none());
            assert!(decode(kind, &903_000u32.to_le_bytes()).is_none());
        }
        let refused = |fence: Fence| {
            let body = serde_json::to_vec(&fence).expect("encode");
            assert!(decode(kind_name(&fence), &body).is_none(), "{fence:?}");
        };
        refused(Fence {
            lease_id: String::new(),
            ..revocation
        });
        refused(Fence {
            command_id: String::new(),
            ..kill.clone()
        });
        refused(Fence {
            lease_id: "l".into(),
            ..kill.clone()
        });
        refused(Fence {
            roster: Roster::default(),
            ..kill
        });
    }
}
