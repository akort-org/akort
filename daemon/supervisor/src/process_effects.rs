use std::sync::Arc;
use std::time::Duration;

use rusqlite::params_from_iter;
use tokio::time::Instant;
use tonic::Status;

use akort_daemon_containment::process::cgroup::{KIND_LEASE_SCOPE, Removal, ScopeFs, Undelegated};
use akort_daemon_containment::process::revocation::{
    Attempted, DrainReport, Effects, Fence, Observed, PendingEffect, Phase, PidfdKill,
    ProcessSignaler, RETRY_BASE, RETRY_CAP, ScopeStep, SessionStep, Signals, begin_observation,
    claim, conclude, decode, scope_step, session_step, settle_effect, write_ahead,
};
use akort_daemon_containment::process::session_proof::{
    GrantedScope, ScopeEnd, decide_sandboxes, find_inits,
};
use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost, SignalOutcome, cgroup};

use crate::daemon::AkortDaemon;
use crate::error::Rejection;
use crate::outbox::{KIND_KILL_PROCESS, PROCESS_EFFECT_KINDS};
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
        let wake = daemon.wakes().on(&PROCESS_EFFECT_KINDS);
        let mut include_retries = true;
        let mut delay: Option<Duration> = None;
        // Absolute: a notification-driven pass never pushes a due retry back.
        let mut retry_at: Option<Instant> = None;
        loop {
            if *shutdown.borrow() {
                break;
            }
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
            let notified = wake.notified();
            tokio::pin!(notified);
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
                .query_map(params_from_iter(PROCESS_EFFECT_KINDS), |row| {
                    Ok(PendingEffect {
                        key: row.get(0)?,
                        kind: row.get(1)?,
                        target_id: row.get(2)?,
                        payload: blob_payload(row, 3)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    let env = daemon.environment_id().to_owned();
    let mut report = DrainReport::default();
    for effect in pending {
        if effect.kind == KIND_LEASE_SCOPE {
            make_scope(daemon, effects, &effect.key, &effect.target_id).await?;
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

/// The post-commit `mkdir` of a granted scope, made inside its settling tx (see `cgroup::make_in_tx`), and the one
/// decision which sandboxes the holder's sessions run in: at the grant, because a crashed CLI leaves nothing to find.
async fn make_scope(
    daemon: &AkortDaemon,
    effects: Effects<'_>,
    key: &str,
    lease_id: &str,
) -> Result<(), Status> {
    let Some(payload) = claim_effect(daemon, key, "leases", lease_id).await? else {
        return Ok(());
    };
    let (key, lease) = (key.to_owned(), lease_id.to_owned());
    let granted: Option<GrantedScope> = payload.and_then(|body| serde_json::from_slice(&body).ok());
    let Some(granted) = granted else {
        tracing::error!(%key, %lease_id, "undecodable lease scope intent: no scope is made and no sandbox recorded");
        return host_tx(daemon, move |tx| {
            settle_effect(tx, &key, "leases", &lease, "undecodable")
        })
        .await;
    };
    let inits = (granted.held.as_deref()).and_then(|held| find_inits(effects.host, held));
    let fs = effects.scopes.clone();
    host_tx(daemon, move |tx| {
        let outcome = cgroup::make_in_tx(tx, fs.as_ref(), &lease, &granted.scope_id);
        decide_sandboxes(tx, &lease, &granted, inits);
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

/// One attempt over a claimed intent: close the scope, observe every local identity, best-effort kill the live ones,
/// ask the session scopes if nothing else can prove the lease free, conclude. A moved lease is only observed.
/// `true` when the intent is pending again for a retry.
async fn run(
    daemon: &AkortDaemon,
    effects: Effects<'_>,
    key: String,
    mut fence: Fence,
    env: &str,
) -> Result<bool, Status> {
    let (host, signaler) = (effects.host, effects.signaler);
    let mut attempted = Attempted::default();
    if fence.is_lease() {
        attempted.removal = close_scope(daemon, effects.scopes, &fence).await?;
        let removal = attempted.removal.clone();
        (fence, attempted.observed_revision) = host_tx(daemon, move |tx| {
            let revision = begin_observation(tx, &mut fence, removal.as_ref());
            Ok((fence, revision))
        })
        .await?;
    }
    let attempt = fence.attempt;
    let stamp = Observed {
        ownership_revision: attempted.observed_revision,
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
        match host_tx(daemon, move |tx| write_ahead(tx, &ahead_key, &ahead)).await? {
            Signals::Superseded => return Ok(false),
            Signals::Withheld => {}
            Signals::Allowed => {
                for (index, pid, start) in &alive {
                    outcomes[*index] = match signaler.kill(*pid, start) {
                        SignalOutcome::Signaled => "signalled",
                        SignalOutcome::NotRunning => "not_running",
                        SignalOutcome::Failed(_) => "failed",
                    };
                }
            }
        }
    } else if fence.is_lease()
        && !matches!(attempted.removal, Some(Removal::Busy | Removal::Failed(_)))
    {
        attempted.sessions =
            end_sessions(daemon, effects.scopes, &fence, attempted.observed_revision).await?;
    }
    attempted.kill_outcome = outcomes.join(",");
    host_tx(daemon, move |tx| conclude(tx, &key, fence, &attempted)).await
}

/// Ends and removes the lease's scope, or for a moved lease removes it only when it is already empty.
async fn close_scope(
    daemon: &AkortDaemon,
    scopes: &Arc<dyn ScopeFs>,
    fence: &Fence,
) -> Result<Option<Removal>, Status> {
    let checked = fence.clone();
    let step = host_tx(daemon, move |tx| Ok(scope_step(tx.state(), &checked))).await?;
    Ok(match step {
        None => None,
        Some(ScopeStep::Remove(parent, scope_id)) => Some(scopes.remove(&parent, &scope_id).await),
        Some(ScopeStep::RemoveIfEmpty(parent, scope_id)) => {
            Some(scopes.remove_if_empty(&parent, &scope_id))
        }
    })
}

/// Asks the session scopes about each agent of the grant, checking the lease in its own tx before every one.
async fn end_sessions(
    daemon: &AkortDaemon,
    scopes: &Arc<dyn ScopeFs>,
    fence: &Fence,
    revision: u64,
) -> Result<Option<ScopeEnd>, Status> {
    let mut answered = 0;
    loop {
        let checked = fence.clone();
        let step = host_tx(daemon, move |tx| {
            session_step(tx, &checked, revision, answered)
        })
        .await?;
        match step {
            SessionStep::Skip => return Ok(None),
            SessionStep::AllEmpty => return Ok(Some(ScopeEnd::Empty)),
            SessionStep::End(agent, since) => {
                match scopes.sessions().end_all(&agent, since).await {
                    ScopeEnd::Empty => answered += 1,
                    unfinished => return Ok(Some(unfinished)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::test_support::TempDir;

    struct IdleHost(mpsc::UnboundedSender<()>);

    impl ProcessHost for IdleHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Unknown
        }

        fn worker_idle(&self) {
            let _ = self.0.send(());
        }
    }

    async fn idle(passes: &mut mpsc::UnboundedReceiver<()>) {
        tokio::time::timeout(Duration::from_secs(10), passes.recv())
            .await
            .expect("the worker drained and went idle")
            .expect("the worker runs");
    }

    #[tokio::test]
    async fn a_commit_of_each_kind_wakes_the_idle_worker() {
        let dir = TempDir::new("process-effects-wake");
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir.0)).expect("open daemon");
        let (sender, mut passes) = mpsc::unbounded_channel();
        let worker = spawn_process_effects_worker(
            daemon.clone(),
            Arc::new(IdleHost(sender)),
            Arc::new(PidfdKill),
        );
        idle(&mut passes).await;
        for kind in PROCESS_EFFECT_KINDS {
            // An undecodable intent is settled without touching any process.
            host_tx(&daemon, move |tx| {
                tx.enqueue(kind, kind, ("processes", "p1"), b"{".to_vec());
                Ok(())
            })
            .await
            .expect("commit");
            idle(&mut passes).await;
            let state: String = daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT state FROM outbox WHERE intent_key = ?1",
                        [kind],
                        |row| row.get(0),
                    )?)
                })
                .await
                .expect("read");
            assert_eq!(state, "done", "{kind}");
        }
        daemon.shutdown();
        tokio::time::timeout(Duration::from_secs(10), worker)
            .await
            .expect("the worker exits on shutdown")
            .expect("join");
    }
}
