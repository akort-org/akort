use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;
use tokio::time::Instant;
use tonic::Status;

use akort_daemon_containment::process::cgroup::{KIND_LEASE_SCOPE, ScopeFs, Undelegated};
use akort_daemon_containment::process::revocation::{
    DrainReport, Effects, Fence, Observed, PendingEffect, Phase, PidfdKill, ProcessSignaler,
    RETRY_BASE, RETRY_CAP, claim, conclude, decode, persist, removable_scope, settle_effect,
    superseded,
};
use akort_daemon_containment::process::{
    Liveness, ProcessHost, ProcfsHost, SignalOutcome, cgroup, holder_processes, ownership_revision,
};

use crate::daemon::AkortDaemon;
use crate::error::Rejection;
use crate::outbox::{KIND_KILL_PROCESS, KIND_LEASE_REVOCATION};
use crate::storage::{Tx, blob_payload};

/// Starts the process-effects worker; it exits on daemon shutdown.
pub fn spawn_revocation_worker(daemon: Arc<AkortDaemon>) -> tokio::task::JoinHandle<()> {
    spawn_process_effects_worker(daemon, Arc::new(ProcfsHost), Arc::new(PidfdKill))
}

/// `spawn_revocation_worker` over an injected process host and signaler, without a delegated cgroup subtree.
pub fn spawn_process_effects_worker(
    daemon: Arc<AkortDaemon>,
    host: Arc<dyn ProcessHost>,
    signaler: Arc<dyn ProcessSignaler>,
) -> tokio::task::JoinHandle<()> {
    spawn_scoped_effects_worker(daemon, host, signaler, Arc::new(Undelegated))
}

/// The process-effects worker over an injected host, signaler and delegated scope subtree.
pub fn spawn_scoped_effects_worker(
    daemon: Arc<AkortDaemon>,
    host: Arc<dyn ProcessHost>,
    signaler: Arc<dyn ProcessSignaler>,
    scopes: Arc<dyn ScopeFs>,
) -> tokio::task::JoinHandle<()> {
    let mut shutdown = daemon.shutdown_receiver();
    tokio::spawn(async move {
        let notify = daemon.process_effects_notify().clone();
        let mut include_retries = true;
        let mut delay: Option<Duration> = None;
        // Absolute: a notification-driven pass never pushes a due retry back.
        let mut retry_at: Option<Instant> = None;
        loop {
            if *shutdown.borrow() {
                break;
            }
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let effects = Effects {
                host: host.as_ref(),
                signaler: signaler.as_ref(),
                scopes: &scopes,
            };
            let drained = drain_effects(&daemon, effects, include_retries).await;
            let retry = match drained {
                Ok(report) => report.retries_pending > 0,
                Err(status) => {
                    if *shutdown.borrow() {
                        break;
                    }
                    tracing::warn!(%status, "process-effects drain failed; retrying");
                    true
                }
            };
            if include_retries || retry_at.is_none() {
                delay = retry.then(|| delay.map_or(RETRY_BASE, |delay| (delay * 2).min(RETRY_CAP)));
                retry_at = delay.map(|delay| Instant::now() + delay);
            }
            include_retries = false;
            let deadline = retry_at.unwrap_or_else(Instant::now);
            if retry_at.is_none() && !notified.as_mut().enable() {
                host.worker_idle();
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep_until(deadline), if retry_at.is_some() => {
                    include_retries = true;
                    retry_at = None;
                }
                _ = &mut notified => {}
            }
        }
    })
}

/// One pass over pending process effects without a delegated subtree; `include_retries` also runs retry attempts.
pub async fn drain_process_effects(
    daemon: &AkortDaemon,
    host: &dyn ProcessHost,
    signaler: &dyn ProcessSignaler,
    include_retries: bool,
) -> Result<DrainReport, Status> {
    let effects = Effects {
        host,
        signaler,
        scopes: &(Arc::new(Undelegated) as Arc<dyn ScopeFs>),
    };
    drain_effects(daemon, effects, include_retries).await
}

/// One pass over pending process effects; `include_retries` also runs retry attempts.
pub async fn drain_effects(
    daemon: &AkortDaemon,
    effects: Effects<'_>,
    include_retries: bool,
) -> Result<DrainReport, Status> {
    let pending = daemon
        .query_ledger(|sql| {
            let mut stmt = sql.prepare(
                "SELECT intent_key, kind, target_id, payload FROM outbox
                 WHERE kind IN (?1, ?2, ?3) AND state IN ('pending', 'claimed')
                 ORDER BY created_cursor, intent_key",
            )?;
            let rows = stmt
                .query_map(
                    params![KIND_LEASE_REVOCATION, KIND_KILL_PROCESS, KIND_LEASE_SCOPE],
                    |row| {
                        Ok(PendingEffect {
                            key: row.get(0)?,
                            kind: row.get(1)?,
                            target_id: row.get(2)?,
                            payload: blob_payload(row, 3)?,
                        })
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    let env = daemon.environment_id().to_owned();
    let mut report = DrainReport::default();
    for effect in pending {
        if effect.kind == KIND_LEASE_SCOPE {
            make_scope(daemon, effects.scopes, &effect.key, &effect.target_id).await?;
            report.processed += 1;
            continue;
        }
        let target_kind = if effect.kind == KIND_KILL_PROCESS {
            "processes"
        } else {
            "leases"
        };
        let (kind, key, target) = (&effect.kind, &effect.key, &effect.target_id);
        let listed = (effect.payload.as_deref()).and_then(|body| decode(kind, body));
        if listed.is_some_and(|fence| fence.backoff) && !include_retries {
            report.retries_pending += 1;
            continue;
        }
        // Decoded from the payload read under the claim: the listing's copy may predate a rewrite.
        let Some(payload) = claim_effect(daemon, key, target_kind, target).await? else {
            continue;
        };
        let Some(fence) = payload.and_then(|body| decode(kind, &body)) else {
            tracing::error!(%kind, %key, %target, "undecodable process effect: nothing was signalled or released");
            let (key, target) = (key.clone(), target.clone());
            host_tx(daemon, move |tx| {
                settle_effect(tx, &key, target_kind, &target, "undecodable")
            })
            .await?;
            continue;
        };
        let retry = run(daemon, effects, effect.key, fence, &env).await?;
        report.processed += 1;
        if retry {
            report.retries_pending += 1;
        }
    }
    Ok(report)
}

/// The post-commit `mkdir` of a granted scope, made inside its settling tx (see `cgroup::make_in_tx`).
async fn make_scope(
    daemon: &AkortDaemon,
    scopes: &Arc<dyn ScopeFs>,
    key: &str,
    lease_id: &str,
) -> Result<(), Status> {
    let Some(payload) = claim_effect(daemon, key, "leases", lease_id).await? else {
        return Ok(());
    };
    let scope_id = payload
        .and_then(|body| String::from_utf8(body).ok())
        .unwrap_or_default();
    let (fs, key, lease) = (scopes.clone(), key.to_owned(), lease_id.to_owned());
    host_tx(daemon, move |tx| {
        let outcome = cgroup::make_in_tx(tx, fs.as_ref(), &lease, &scope_id);
        settle_effect(tx, &key, "leases", &lease, outcome)
    })
    .await
}

async fn host_tx<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Status> {
    daemon
        .host(decide)
        .await?
        .map_err(|rejection| Status::internal(format!("{:?}", rejection.issue())))
}

async fn claim_effect(
    daemon: &AkortDaemon,
    key: &str,
    target_kind: &'static str,
    target_id: &str,
) -> Result<Option<Option<Vec<u8>>>, Status> {
    let (key, target) = (key.to_owned(), target_id.to_owned());
    host_tx(daemon, move |tx| claim(tx, &key, target_kind, &target)).await
}

/// One attempt over a claimed intent: observe every local identity, best-effort kill the live ones, conclude.
/// `true` when the intent is pending again for a retry.
async fn run(
    daemon: &AkortDaemon,
    effects: Effects<'_>,
    key: String,
    mut fence: Fence,
    env: &str,
) -> Result<bool, Status> {
    let (host, signaler) = (effects.host, effects.signaler);
    let mut removal = None;
    if let Some(parent) = daemon.read(|state| removable_scope(state, &fence)) {
        let scope_id = fence
            .scope
            .as_ref()
            .map(|pin| pin.scope_id.clone())
            .unwrap_or_default();
        removal = Some(effects.scopes.remove(&parent, &scope_id).await);
    }
    let mut revision = 0;
    if fence.is_lease() {
        let holder = fence.holder_id.clone();
        let (current, observed_revision) = daemon.read(|state| {
            (
                holder_processes(state, &holder),
                ownership_revision(state, &holder),
            )
        });
        fence.overflow |= !fence.roster.bind_registered(&current);
        revision = observed_revision;
    }
    let attempt = fence.attempt;
    let stamp = Observed {
        ownership_revision: revision,
        fence: fence.fence,
        attempt,
    };
    // Per identity, what this attempt did; a direct kill retires with it.
    let mut outcomes = Vec::with_capacity(fence.roster.0.len());
    let mut alive = Vec::new();
    for (index, member) in fence.roster.0.iter_mut().enumerate() {
        let id = &member.identity;
        if id.environment_id != env {
            outcomes.push("unknown");
            continue;
        }
        let (phase, outcome) = match host.inspect(id.pid, &id.start_identity) {
            Liveness::Alive => {
                alive.push((index, id.pid, id.start_identity.clone()));
                (Phase::Alive(attempt), "failed")
            }
            Liveness::Exited | Liveness::Reused => (Phase::Exited(attempt), "not_running"),
            Liveness::Unknown => (Phase::Unknown(attempt), "unknown"),
        };
        member.phase = phase;
        member.observed = Some(stamp.clone());
        outcomes.push(outcome);
    }
    if !alive.is_empty() {
        let (ahead, ahead_key) = (fence.clone(), key.clone());
        let proceed = host_tx(daemon, move |tx| {
            if superseded(tx, &ahead_key, &ahead)? {
                return Ok(false);
            }
            persist(tx, &ahead_key, &ahead)?;
            Ok(true)
        })
        .await?;
        if !proceed {
            return Ok(false);
        }
        for (index, pid, start) in &alive {
            outcomes[*index] = match signaler.kill(*pid, start) {
                SignalOutcome::Signaled => "signalled",
                SignalOutcome::NotRunning => "not_running",
                SignalOutcome::Failed(_) => "failed",
            };
        }
    }
    let (env, outcome) = (env.to_owned(), outcomes.join(","));
    host_tx(daemon, move |tx| {
        conclude(tx, &key, fence, revision, &env, &outcome, removal)
    })
    .await
}
