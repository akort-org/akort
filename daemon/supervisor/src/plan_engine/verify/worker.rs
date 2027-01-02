//! The `verify:<attempt_id>` outbox consumer: snapshot worktree, mutation proof, manifest spool, recovery.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_daemon_workspace::docs::stale::DocChanges;
use akort_proto::v1;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tonic::Status;

use super::evaluate::{Verdict, evaluate, persist_attempt};
use super::run_command::{CommandRunner, Direct, Placed};
use super::spool::journal_path;
use super::{
    DiffBudget, LEASE_REQUIRED, ManifestRecord, Settlement, VERIFY_KIND, VerifyCommand,
    VerifyConfig, attempt_of, current_attempt, intent_key, lane_policy, reconciled_baseline,
    require_verify_lease, settle,
};
use crate::bound::doc_changes::doc_changes;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue, issue_status};
use crate::plan_engine::{canonical_path, canonical_scope};
use crate::state::{DaemonState, FailedEntry};
use crate::storage::Tx;

pub use super::evaluate::run_attempt;
pub(crate) use super::recover::recover;
pub use super::recover::{spawn_verify_worker, sweep_orphans};

pub(super) type EntryStatus = v1::VerificationEntryStatus;

/// Attempts this process is executing; claims register under this lock and the sweep rechecks it per file.
static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// Pause after a failed run, whose row may still be pending without another commit to wake for it.
const RETRY_PAUSE: Duration = Duration::from_secs(5);
pub(super) const ORPHAN_AGE_HOURS: i64 = 24;
pub(super) const MAX_FAILED_ENTRIES: usize = 20;
pub(super) const TRASH_DIR: &str = ".trash";
/// Single-flight recovery: one pass owns every stranded claim from read through cleanup and requeue.
pub(super) static RECOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub const SNAPSHOT_MUTATED: &str = "SNAPSHOT_MUTATED";
pub const SNAPSHOT_UNAVAILABLE: &str = "SNAPSHOT_UNAVAILABLE";
pub const DIFF_UNAVAILABLE: &str = "DIFF_UNAVAILABLE";
pub const DIFF_MEMORY_LIMIT_EXCEEDED: &str = "DIFF_MEMORY_LIMIT_EXCEEDED";
pub const REPO_UNBOUND: &str = "REPO_UNBOUND";
/// The lane belongs to no project, so its commands have no slice to run in.
pub const PROJECT_UNKNOWN: &str = "PROJECT_UNKNOWN";
/// `MEMORY_LIMIT_UNAVAILABLE:<why>`: the project has a memory limit this computer cannot apply.
pub const MEMORY_LIMIT_UNAVAILABLE: &str = "MEMORY_LIMIT_UNAVAILABLE";
pub const FAILED_ENTRIES: &str = "FAILED_ENTRIES";
pub const BUDGET_EXCEEDED: &str = "BUDGET_EXCEEDED";
/// A submitted id that names a tag (or other object) peeling to a different commit: settled as a failed verdict, because decide cannot inspect objects.
pub const NOT_A_COMMIT: &str = "NOT_A_COMMIT";

pub(super) fn in_flight() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes an attempt from `IN_FLIGHT` when its executor stops, including on a simulated crash.
struct FlightGuard(String);

impl Drop for FlightGuard {
    fn drop(&mut self) {
        in_flight().remove(&self.0);
    }
}

/// The FileLock grant an attempt's raw paths (both sides of R/C) must stay inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathScope {
    /// No grant check; only for direct `run_attempt` callers such as tests.
    Unrestricted,
    /// Canonical repo-relative paths granted to the lane at the attempt's `scope_grant_version`.
    Granted(BTreeSet<String>),
}

impl PathScope {
    pub(super) fn allows(&self, path: &str) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::Granted(paths) => canonical_path(path).is_some_and(|path| {
                paths.contains(&path)
                    || path
                        .match_indices('/')
                        .any(|(slash, _)| paths.contains(&path[..=slash]))
            }),
        }
    }
}

/// Everything one attempt needs, independent of the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptSpec {
    /// UUID; names the snapshot, spool and recovery journal.
    pub attempt_id: String,
    /// Bound repo root; `None` settles `REPO_UNBOUND`.
    pub repo: Option<PathBuf>,
    /// Baseline commit SHA.
    pub base: String,
    /// Attested head commit SHA.
    pub head: String,
    pub scope: PathScope,
    pub commands: Vec<VerifyCommand>,
    pub budget: Option<DiffBudget>,
}

/// One attempt's result; it is journaled durably before its manifest is published.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptOutcome {
    pub attempt_id: String,
    pub passed: bool,
    pub reason: Option<String>,
    /// The first `MAX_FAILED_ENTRIES` non-passing entries, in stream order.
    pub failed_entries: Vec<FailedEntry>,
    pub failed_entries_total: u64,
    pub manifest: ManifestRecord,
}

/// Where `run_one` stops; the earlier variants simulate a crash at that durability boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAt {
    Settled,
    /// Journal fsynced, manifest still in the spool (not yet published into `sha256/`).
    Journaled,
    /// Manifest published and fsynced; the settlement commit never happened.
    ManifestDurable,
}

/// Drains `verify:*` intents until daemon shutdown; one attempt at a time (verify lease capacity 1).
pub(crate) async fn run(daemon: Arc<AkortDaemon>, config: VerifyConfig) {
    let Some(config) = config.resolved(daemon.state_dir()) else {
        tracing::warn!("verify worker disabled: no state dir and no verify roots configured");
        return;
    };
    let mut shutdown = daemon.shutdown_receiver();
    let wake = daemon.wakes().on(&[VERIFY_KIND]);
    loop {
        if *shutdown.borrow() {
            break;
        }
        let failed = match run_one(&daemon, &config, StopAt::Settled).await {
            Ok(Some(_)) => continue,
            Ok(None) => false,
            Err(status) => {
                if *shutdown.borrow() {
                    break;
                }
                tracing::warn!(code = "verify_attempt_error", %status, "verify attempt failed; the claim is left for recovery");
                true
            }
        };
        tokio::select! {
            biased;
            _ = shutdown.changed() => {}
            () = wake.notified() => {}
            () = tokio::time::sleep(RETRY_PAUSE), if failed => {}
        }
    }
}

/// Claims the oldest pending `verify:*` intent, runs it off the async runtime, then settles it under the writer.
pub async fn run_one(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    stop: StopAt,
) -> Result<Option<AttemptOutcome>, Status> {
    let config = config
        .resolved(daemon.state_dir())
        .ok_or_else(|| Status::failed_precondition("verify roots unresolved"))?;
    let Some(claim) = daemon.host(claim_next).await?.map_err(issue_status)? else {
        return Ok(None);
    };
    let flight = Arc::new(FlightGuard(claim.spec.attempt_id.clone()));
    let publish = stop != StopAt::Journaled;
    let outcome = run_claim(daemon, &config, &claim, publish, flight.clone()).await?;
    if stop == StopAt::Settled {
        let reading = doc_changes(daemon, &claim.lane_id, &outcome.attempt_id);
        let docs = unless_stopping(daemon, reading).await??;
        settle_outcome(
            daemon,
            &config,
            &claim.lane_id,
            claim.claim_generation,
            &outcome,
            docs,
        )
        .await?;
    }
    Ok(Some(outcome))
}

/// Drops `work` once the daemon stops; what it had claimed stays for the next recovery.
pub(super) async fn unless_stopping<T>(
    daemon: &AkortDaemon,
    work: impl Future<Output = T>,
) -> Result<T, Status> {
    let mut shutdown = daemon.shutdown_receiver();
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|stopped| *stopped) => {
            Err(Status::unavailable("the daemon stops; verify claims are left for the next recovery"))
        }
        done = work => Ok(done),
    }
}

/// Runs a claimed attempt to its journaled outcome; its thread holds `flight`, so recovery waits for it even if the caller goes away.
async fn run_claim(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    claim: &Claim,
    publish: bool,
    flight: Arc<FlightGuard>,
) -> Result<AttemptOutcome, Status> {
    let runner = command_runner(daemon, claim);
    let (spec, config, blocked) = (claim.spec.clone(), config.clone(), claim.blocked.clone());
    tokio::task::spawn_blocking(move || {
        let _flight = flight;
        persist_attempt(
            &spec,
            &config,
            publish,
            |snapshot_root, spool| match blocked {
                Some(reason) => Ok(Verdict::failed(reason)),
                None => evaluate(&spec, &config, &*runner, snapshot_root, spool),
            },
        )
    })
    .await
    .map_err(|error| Status::internal(format!("verify task failed: {error}")))?
    .map_err(|error| Status::internal(format!("verify attempt got no verdict: {error}")))
}

/// Commands run in their project's slice wherever the daemon has [`Resources`](akort_daemon_containment::resources::Resources).
fn command_runner(daemon: &AkortDaemon, claim: &Claim) -> Box<dyn CommandRunner + Send> {
    match daemon.resources() {
        None => Box::new(Direct),
        Some(resources) => Box::new(Placed {
            runtime: tokio::runtime::Handle::current(),
            core: daemon.core().clone(),
            resources: resources.clone(),
            project_id: claim.project_id.clone(),
            attempt_id: claim.spec.attempt_id.clone(),
            generation: claim.claim_generation,
        }),
    }
}

struct Claim {
    lane_id: String,
    claim_generation: u64,
    /// Read lane → mission → project in the claiming transaction; empty only when `blocked`.
    project_id: String,
    spec: AttemptSpec,
    /// Why the attempt fails without running: no project, a missing VERIFY lease, or a baseline conflict path the lane does not hold.
    blocked: Option<String>,
}

/// Writer-side claim: retires intents whose tuple no longer holds, then claims one and registers it in flight.
fn claim_next(tx: &mut Tx) -> Result<Option<Claim>, Rejection> {
    loop {
        let row: Option<(String, String)> = tx
            .sql
            .query_row(
                "SELECT intent_key, target_id FROM outbox WHERE kind = ?1 AND state = 'pending'
                 ORDER BY created_cursor LIMIT 1",
                params![VERIFY_KIND],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_error)?;
        let Some((key, lane_id)) = row else {
            return Ok(None);
        };
        let attempt_id = attempt_of(&key)
            .filter(|attempt_id| uuid::Uuid::parse_str(attempt_id).is_ok())
            .unwrap_or_default()
            .to_owned();
        let Ok((attestation, bound)) = current_attempt(tx, &lane_id, &attempt_id) else {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state = 'pending'",
                    params![key],
                )
                .map_err(sql_error)?;
            continue;
        };
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'claimed', claim_generation = claim_generation + 1
                 WHERE intent_key = ?1 AND state = 'pending'",
                params![key],
            )
            .map_err(sql_error)?;
        let claim_generation = bound.claim_generation + 1;
        let policy = lane_policy(tx.state(), &lane_id);
        let mut granted: BTreeSet<String> = tx
            .rows::<v1::FileLock>()
            .values()
            .filter(|lock| {
                lock.holder_lane_id == lane_id
                    && lock.repo_id == attestation.repo_id
                    && lock.ownership_version <= attestation.scope_grant_version
            })
            .filter_map(|lock| canonical_scope(&lock.canonical_path))
            .collect();
        let held = PathScope::Granted(granted.clone());
        // Paths dirty at adoption predate the lane's work, so the diff exempts them as exact files.
        granted.extend(
            bound
                .binding
                .adopted_dirty
                .iter()
                .filter_map(|path| canonical_path(path)),
        );
        let spec = AttemptSpec {
            attempt_id,
            repo: bound.binding.repo_root.map(PathBuf::from),
            base: attestation.baseline_id.clone(),
            head: attestation.head_sha.clone(),
            scope: PathScope::Granted(granted),
            commands: policy.commands,
            budget: policy.budget,
        };
        let lease_missing = tx
            .get::<v1::PlanNode>(&lane_id)
            .is_some_and(|node| require_verify_lease(tx.state(), tx.env, node).is_err());
        // `current_attempt` compared this binding with the current rows in this transaction.
        let project_id = bound.binding.project_id;
        let blocked = if project_id.is_empty() {
            Some(PROJECT_UNKNOWN.to_owned())
        } else if lease_missing {
            Some(LEASE_REQUIRED.to_owned())
        } else {
            unheld_conflict(tx.state(), &lane_id, &held).map(out_of_scope)
        };
        in_flight().insert(spec.attempt_id.clone());
        return Ok(Some(Claim {
            lane_id,
            claim_generation,
            project_id,
            spec,
            blocked,
        }));
    }
}

/// The first path on which building the lane's baseline conflicted and which it holds no grant for.
fn unheld_conflict<'a>(state: &'a DaemonState, lane_id: &str, held: &PathScope) -> Option<&'a str> {
    reconciled_baseline(state, lane_id)?
        .conflicts
        .iter()
        .map(String::as_str)
        .find(|path| !held.allows(path))
}

pub(super) fn out_of_scope(path: &str) -> String {
    format!("OUT_OF_SCOPE:{path}")
}

pub(super) fn sql_error(_: rusqlite::Error) -> Rejection {
    issue(v1::IssueCode::Unsupported)
}

/// Settles under the writer with the attempt's [`doc_changes`]; a stale or rejected settlement discards the claim instead.
pub(super) async fn settle_outcome(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    lane_id: &str,
    claim_generation: u64,
    outcome: &AttemptOutcome,
    docs: Option<DocChanges>,
) -> Result<(), Status> {
    let (lane, attempt) = (lane_id.to_owned(), outcome.attempt_id.clone());
    let (passed, manifest) = (outcome.passed, outcome.manifest.clone());
    let (failed_entries, failed_entries_total) =
        (outcome.failed_entries.clone(), outcome.failed_entries_total);
    let settled = daemon
        .host(move |tx| {
            let settlement = Settlement {
                claim_generation,
                manifest,
                failed_entries,
                failed_entries_total,
            };
            settle(
                tx,
                &lane,
                &attempt,
                passed,
                docs.as_ref(),
                Some(&settlement),
            )
        })
        .await?;
    if let Err(rejection) = settled {
        tracing::info!(attempt_id = %outcome.attempt_id, issue = ?rejection.code(), "verify attempt discarded");
        let key = intent_key(&outcome.attempt_id);
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
                        params![key, claim_generation as i64],
                    )
                    .map_err(sql_error)
            })
            .await?
            .map_err(issue_status)?;
    }
    if let Ok(path) = journal_path(config, &outcome.attempt_id) {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
