//! The steps of one revocation attempt, each decided in one transaction directly before it acts, and the proofs that
//! release a lease without its Owner.

use akort_proto::v1;
use chrono::{DateTime, Utc};

use super::super::cgroup::{self, Removal};
use super::super::ownership_revision;
use super::super::session_proof::{
    ScopeEnd, granted_processes, on_record, sandboxes_cover, unmoved,
};
use super::{
    Fence, Identity, MOVED_REASON, Phase, local, persist, revocation_attempts, revoking_at,
    still_revoking, superseded,
};
use crate::clock::from_ts;
use crate::error::Rejection;
use crate::state::{DaemonState, HeldSandboxes, LeaseScopeState, ScopeParent};
use crate::storage::Tx;

/// How an attempt closes the lease's scope: its recorded parent and id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeStep {
    /// Unmoved: `cgroup.kill`, then `rmdir`.
    Remove(ScopeParent, String),
    /// Moved: a plain `rmdir`, so a launch that still holds its `cgroup.procs` cannot join after a confirmation.
    RemoveIfEmpty(ScopeParent, String),
}

/// The step for a made, still-present scope while the lease is REVOKING at this fence. Read directly before it runs.
pub fn scope_step(state: &DaemonState, fence: &Fence) -> Option<ScopeStep> {
    if !fence.is_lease() || !revoking_at(state, fence) {
        return None;
    }
    let scope = state.internal.lease_scopes.get(&fence.lease_id)?;
    if scope.state == LeaseScopeState::Removed {
        return None;
    }
    let (parent, scope_id) = (scope.parent.clone()?, scope.scope_id.clone());
    Some(if unmoved(state, &fence.lease_id) {
        ScopeStep::Remove(parent, scope_id)
    } else {
        ScopeStep::RemoveIfEmpty(parent, scope_id)
    })
}

/// Starts an attempt's observation: records a proven scope removal, then binds the grant's current processes and,
/// while unmoved, its sandbox inits. Returns the ownership revision observed.
pub fn begin_observation(tx: &mut Tx, fence: &mut Fence, removal: Option<&Removal>) -> u64 {
    if removal == Some(&Removal::Gone)
        && let Some(scope) = tx.internal().lease_scopes.get_mut(&fence.lease_id)
    {
        scope.state = LeaseScopeState::Removed;
    }
    let state = tx.state();
    fence.overflow |= !fence
        .roster
        .bind_registered(&granted_processes(state, &fence.lease_id));
    if unmoved(state, &fence.lease_id)
        && let Some(scope) = state.internal.lease_scopes.get(&fence.lease_id)
        && let HeldSandboxes::Known(inits) = &scope.sandboxes
    {
        for init in inits {
            fence.overflow |= !fence.roster.bind(Identity {
                process_ref: format!("sandbox:{}", init.session),
                environment_id: tx.env.to_owned(),
                pid: init.pid,
                start_identity: init.start_identity.clone(),
            });
        }
    }
    ownership_revision(state, &fence.holder_id)
}

/// Whether an attempt may signal its live identities, checked in the tx that writes the attempt ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signals {
    Superseded,
    /// The lease moved: observe only.
    Withheld,
    Allowed,
}

pub fn write_ahead(tx: &mut Tx, key: &str, fence: &Fence) -> Result<Signals, Rejection> {
    if superseded(tx, key, fence)? {
        return Ok(Signals::Superseded);
    }
    persist(tx, key, fence)?;
    if fence.is_lease() && !unmoved(tx.state(), &fence.lease_id) {
        return Ok(Signals::Withheld);
    }
    Ok(Signals::Allowed)
}

/// What to ask the session scopes next, decided in one tx directly before each `end_all`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStep {
    /// Another proof holds, or none can: nothing may be ended.
    Skip,
    End(String, DateTime<Utc>),
    /// Every agent of the grant answered `Empty`.
    AllEmpty,
}

/// The step after `answered` agents of the grant answered `Empty`.
pub fn session_step(
    tx: &Tx,
    fence: &Fence,
    observed_revision: u64,
    answered: usize,
) -> Result<SessionStep, Rejection> {
    if !fence.is_lease()
        || !still_revoking(tx, fence)
        || shared_gap(tx, fence, observed_revision)?.is_some()
        || scope_proves(tx, fence, observed_revision)
        || sandbox_proves(tx, fence)
    {
        return Ok(SessionStep::Skip);
    }
    let state = tx.state();
    let since = state
        .get::<v1::Lease>(&fence.lease_id)
        .and_then(|lease| lease.acquired_at.as_ref())
        .and_then(from_ts);
    let (Some(scope), Some(since)) = (state.internal.lease_scopes.get(&fence.lease_id), since)
    else {
        return Ok(SessionStep::Skip);
    };
    // Nothing is known of a holder that is no agent or lane, so its `Empty` would prove nothing.
    if !on_record(state, &scope.granted_agents) {
        return Ok(SessionStep::Skip);
    }
    let mut agents = scope
        .granted_agents
        .iter()
        .filter(|id| state.get::<v1::PlanNode>(id).is_none());
    Ok(match agents.nth(answered) {
        Some(agent) => SessionStep::End(agent.clone(), since),
        None if answered > 0 => SessionStep::AllEmpty,
        None => SessionStep::Skip,
    })
}

/// What one attempt saw and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attempted {
    pub observed_revision: u64,
    pub kill_outcome: String,
    pub removal: Option<Removal>,
    /// The session scopes' last answer, `None` when they were not asked; `Empty` only when all agents answered it.
    pub sessions: Option<ScopeEnd>,
}

/// Whether the lease is proven free (`Err`: why not), by its own scope, its holder's sandboxes or the session scopes.
pub(super) fn proof(
    tx: &Tx,
    fence: &Fence,
    attempted: &Attempted,
) -> Result<Result<(), String>, Rejection> {
    if let Some(gap) = shared_gap(tx, fence, attempted.observed_revision)? {
        return Ok(Err(gap.to_owned()));
    }
    if scope_proves(tx, fence, attempted.observed_revision) || sandbox_proves(tx, fence) {
        return Ok(Ok(()));
    }
    Ok(match &attempted.sessions {
        Some(ScopeEnd::Empty) => Ok(()),
        Some(ScopeEnd::Unprovable(why)) => Err(format!(
            "not every session of its holder can be checked: {why}"
        )),
        Some(ScopeEnd::Busy(_)) | None => {
            Err("not every session of its holder can be checked".to_owned())
        }
    })
}

/// The conditions every proof shares: unmoved, no row of the lease unreadable, and every identity on the roster is
/// local and was seen gone in this very attempt.
fn shared_gap(
    tx: &Tx,
    fence: &Fence,
    observed_revision: u64,
) -> Result<Option<&'static str>, Rejection> {
    if !unmoved(tx.state(), &fence.lease_id) {
        return Ok(Some(MOVED_REASON));
    }
    if fence.degraded || revocation_attempts(tx, &fence.lease_id, fence.fence)?.1 {
        return Ok(Some("an earlier record of this lease cannot be read"));
    }
    if fence.overflow {
        return Ok(Some("its holder has too many processes to check"));
    }
    if local(fence, tx.env).count() != fence.roster.0.len() {
        return Ok(Some("a process of its holder runs on another machine"));
    }
    let seen_gone = fence.roster.0.iter().all(|member| {
        member.phase == Phase::Exited(fence.attempt)
            && member.observed.as_ref().is_some_and(|seen| {
                seen.fence == fence.fence && seen.ownership_revision == observed_revision
            })
    });
    Ok((!seen_gone).then_some("a process of its holder was not seen to end"))
}

fn roster_keys(fence: &Fence) -> Vec<String> {
    let members = fence.roster.0.iter();
    members
        .map(|member| cgroup::member_key(member.identity.pid, &member.identity.start_identity))
        .collect()
}

/// The lease's own scope was made under a recorded parent, is proven Removed, covered every process from the grant on
/// (`cgroup::coverage_holds`), and no launch authorization is unresolved.
fn scope_proves(tx: &Tx, fence: &Fence, observed_revision: u64) -> bool {
    let (Some(pin), Some(scope)) = (
        &fence.scope,
        tx.internal_ref().lease_scopes.get(&fence.lease_id),
    ) else {
        return false;
    };
    scope.scope_id == pin.scope_id
        && scope.parent.is_some()
        && cgroup::coverage_holds(tx.state(), &fence.lease_id)
        && scope.state == LeaseScopeState::Removed
        && scope.reservations.is_empty()
        && pin.ownership_revision == observed_revision
        && roster_keys(fence)
            .iter()
            .all(|key| scope.members.contains(key))
}

fn sandbox_proves(tx: &Tx, fence: &Fence) -> bool {
    let scope = tx.internal_ref().lease_scopes.get(&fence.lease_id);
    scope.is_some_and(|scope| sandboxes_cover(scope, &roster_keys(fence)))
}
