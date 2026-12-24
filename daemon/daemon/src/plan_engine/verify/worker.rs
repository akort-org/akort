//! The `verify:<attempt_id>` outbox consumer: snapshot worktree, mutation proof, manifest spool, recovery.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_proto::v1;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tonic::Status;

use super::git::{TempHome, pinned_git};
use super::{
    DiffBudget, DiffCounts, DiffSink, LEASE_REQUIRED, MANIFEST_MEDIA_TYPE, ManifestRecord,
    RawEntry, Settlement, VERIFY_KIND, VerifyAbort, VerifyCommand, VerifyConfig, attempt_of,
    attempt_row, current_attempt, git, intent_key, lane_policy, manifest_path, reconciled_baseline,
    require_verify_lease, settle,
};
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue, issue_status};
use crate::plan_engine::{canonical_path, canonical_scope};
use crate::state::{DaemonState, FailedEntry};
use crate::storage::Tx;

type EntryStatus = v1::VerificationEntryStatus;

/// Wakes the worker after a decide enqueues; the claim runs on the writer, so it always sees the commit.
static WAKE: Notify = Notify::const_new();
/// Attempts this process is executing; claims register under this lock and the sweep rechecks it per file.
static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// Fallback tick: storage only signals agent outbox kinds, and the wake permit is process-wide.
const IDLE_TICK: Duration = Duration::from_secs(5);
const ORPHAN_AGE_HOURS: i64 = 24;
const MAX_FAILED_ENTRIES: usize = 20;
const TRASH_DIR: &str = ".trash";
/// Single-flight recovery: one pass owns every stranded claim from read through cleanup and requeue.
static RECOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub const SNAPSHOT_MUTATED: &str = "SNAPSHOT_MUTATED";
pub const SNAPSHOT_UNAVAILABLE: &str = "SNAPSHOT_UNAVAILABLE";
pub const DIFF_UNAVAILABLE: &str = "DIFF_UNAVAILABLE";
pub const DIFF_MEMORY_LIMIT_EXCEEDED: &str = "DIFF_MEMORY_LIMIT_EXCEEDED";
pub const REPO_UNBOUND: &str = "REPO_UNBOUND";
pub const FAILED_ENTRIES: &str = "FAILED_ENTRIES";
pub const BUDGET_EXCEEDED: &str = "BUDGET_EXCEEDED";
/// A submitted id that names a tag (or other object) peeling to a different commit: settled as a failed verdict, because decide cannot inspect objects.
pub const NOT_A_COMMIT: &str = "NOT_A_COMMIT";

pub(super) fn wake() {
    WAKE.notify_one();
}

fn in_flight() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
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
    fn allows(&self, path: &str) -> bool {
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
    let mut shutdown = crate::internal::shutdown_tx(&daemon).subscribe();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let woken = WAKE.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        match run_one(&daemon, &config, StopAt::Settled).await {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(status) => {
                if *shutdown.borrow() {
                    break;
                }
                tracing::warn!(%status, "verify attempt failed; the claim is left for recovery");
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => {}
            _ = &mut woken => {}
            _ = tokio::time::sleep(IDLE_TICK) => {}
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
    let _flight = FlightGuard(claim.spec.attempt_id.clone());
    let (spec, attempt_config, blocked) = (claim.spec.clone(), config.clone(), claim.blocked);
    let publish = stop != StopAt::Journaled;
    let outcome = tokio::task::spawn_blocking(move || {
        if let Some(reason) = blocked {
            persist_attempt(&spec, &attempt_config, publish, |_, _| {
                Ok(Verdict::failed(reason))
            })
        } else {
            persist_attempt(&spec, &attempt_config, publish, |snapshot_root, spool| {
                evaluate(&spec, &attempt_config, snapshot_root, spool)
            })
        }
    })
    .await
    .map_err(|error| Status::internal(format!("verify task failed: {error}")))?
    .map_err(|error| Status::internal(format!("verify manifest write failed: {error}")))?;
    if stop == StopAt::Settled {
        settle_outcome(
            daemon,
            &config,
            &claim.lane_id,
            claim.claim_generation,
            &outcome,
        )
        .await?;
    }
    Ok(Some(outcome))
}

struct Claim {
    lane_id: String,
    claim_generation: u64,
    spec: AttemptSpec,
    /// Why the attempt fails without running: a missing VERIFY lease, or a baseline conflict path the lane does not hold.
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
        let blocked = if lease_missing {
            Some(LEASE_REQUIRED.to_owned())
        } else {
            unheld_conflict(tx.state(), &lane_id, &held).map(out_of_scope)
        };
        in_flight().insert(spec.attempt_id.clone());
        return Ok(Some(Claim {
            lane_id,
            claim_generation,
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

fn out_of_scope(path: &str) -> String {
    format!("OUT_OF_SCOPE:{path}")
}

fn sql_error(_: rusqlite::Error) -> Rejection {
    issue(v1::IssueCode::Unsupported)
}

/// Settles under the writer; a stale or rejected settlement discards the claim instead.
async fn settle_outcome(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    lane_id: &str,
    claim_generation: u64,
    outcome: &AttemptOutcome,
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
            settle(tx, &lane, &attempt, passed, Some(&settlement))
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

/// Runs one attempt to a journaled, published manifest without touching the database; `Err` is manifest I/O only.
pub fn run_attempt(spec: &AttemptSpec, config: &VerifyConfig) -> io::Result<AttemptOutcome> {
    persist_attempt(spec, config, true, |snapshot_root, spool| {
        evaluate(spec, config, snapshot_root, spool)
    })
}

/// Spool → fsync → journal `attempt → digest` (fsync) → publish into `sha256/` (rename + dir fsync).
fn persist_attempt(
    spec: &AttemptSpec,
    config: &VerifyConfig,
    publish: bool,
    verdict: impl FnOnce(&Path, &mut Spool) -> io::Result<Verdict>,
) -> io::Result<AttemptOutcome> {
    if uuid::Uuid::parse_str(&spec.attempt_id).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attempt_id must be a UUID",
        ));
    }
    let (snapshot_root, manifest_root) = roots(config)?;
    let mut spool = Spool::create(manifest_root, &spec.attempt_id)?;
    spool.line(&json!({"attempt_id": spec.attempt_id, "base": spec.base, "head": spec.head}))?;
    let verdict = verdict(snapshot_root, &mut spool)?;
    spool.line(&json!({"passed": verdict.passed(), "reason": verdict.reason}))?;
    spool.line(&verdict.counts)?;
    let (digest, size_bytes) = spool.seal()?;
    let outcome = AttemptOutcome {
        attempt_id: spec.attempt_id.clone(),
        passed: verdict.passed(),
        reason: verdict.reason,
        failed_entries: verdict.failed_entries,
        failed_entries_total: verdict.failed_entries_total,
        manifest: ManifestRecord {
            digest,
            size_bytes,
            counts: verdict.counts,
        },
    };
    write_durable(
        &journal_path(config, &spec.attempt_id)?,
        &serde_json::to_vec(&outcome)?,
    )?;
    if publish {
        publish_manifest(config, &spec.attempt_id, &outcome.manifest.digest)?;
    }
    Ok(outcome)
}

fn roots(config: &VerifyConfig) -> io::Result<(&Path, &Path)> {
    match (&config.snapshot_root, &config.manifest_root) {
        (Some(snapshot), Some(manifest)) => Ok((snapshot, manifest)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "verify roots unresolved",
        )),
    }
}

#[derive(Default)]
struct Verdict {
    reason: Option<String>,
    counts: DiffCounts,
    failed_entries: Vec<FailedEntry>,
    failed_entries_total: u64,
}

impl Verdict {
    fn failed(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::default()
        }
    }

    fn passed(&self) -> bool {
        self.reason.is_none()
    }

    fn fail(&mut self, reason: impl Into<String>) {
        self.reason.get_or_insert_with(|| reason.into());
    }
}

fn evaluate(
    spec: &AttemptSpec,
    config: &VerifyConfig,
    snapshot_root: &Path,
    spool: &mut Spool,
) -> io::Result<Verdict> {
    let Some(repo) = spec.repo.as_deref() else {
        return Ok(Verdict::failed(REPO_UNBOUND));
    };
    let home = TempHome::new()?;
    let (Some(base), Some(head)) = (
        resolve_commit(repo, home.path(), &spec.base),
        resolve_commit(repo, home.path(), &spec.head),
    ) else {
        return Ok(Verdict::failed(DIFF_UNAVAILABLE));
    };
    if base != spec.base || head != spec.head {
        return Ok(Verdict::failed(NOT_A_COMMIT));
    }
    let entries_start = spool.position()?;
    let mut sink = ManifestSink {
        spool,
        scope: &spec.scope,
        failed: Vec::new(),
        failed_total: 0,
        io_error: None,
    };
    let diff = git::diff_entries(repo, &base, &head, config, &mut sink);
    let (failed_entries, failed_entries_total, io_error) = (
        std::mem::take(&mut sink.failed),
        sink.failed_total,
        sink.io_error.take(),
    );
    if let Some(error) = io_error {
        return Err(error);
    }
    let mut verdict = match diff {
        Ok(counts) => Verdict {
            reason: (failed_entries_total > 0).then(|| FAILED_ENTRIES.to_owned()),
            counts,
            failed_entries,
            failed_entries_total,
        },
        Err(abort) => {
            spool.rewind(entries_start)?;
            return Ok(Verdict::failed(abort_reason(&abort)));
        }
    };
    if spec
        .budget
        .is_some_and(|budget| budget.exceeded_by(&verdict.counts))
    {
        verdict.fail(BUDGET_EXCEEDED);
    }
    let snapshot = Snapshot {
        repo,
        home: home.path(),
        dir: snapshot_root.join(&spec.attempt_id),
    };
    if snapshot.add(&head).is_err() {
        verdict.fail(SNAPSHOT_UNAVAILABLE);
        return Ok(verdict);
    }
    if !snapshot.pristine(&head) {
        verdict.reason = Some(SNAPSHOT_MUTATED.to_owned());
        return Ok(verdict);
    }
    let target_dir = cargo_target_dir(snapshot_root);
    for (index, command) in spec.commands.iter().enumerate() {
        if !run_command(command, &snapshot.dir, &target_dir) {
            verdict.fail(format!("COMMAND_FAILED:{index}"));
            break;
        }
    }
    if !snapshot.pristine(&head) {
        verdict.reason = Some(SNAPSHOT_MUTATED.to_owned());
    }
    Ok(verdict)
}

fn abort_reason(abort: &VerifyAbort) -> String {
    match abort {
        VerifyAbort::Status(EntryStatus::DiffMemoryLimitExceeded) => {
            DIFF_MEMORY_LIMIT_EXCEEDED.to_owned()
        }
        VerifyAbort::Status(_) => DIFF_UNAVAILABLE.to_owned(),
        VerifyAbort::OutOfScope(path) => out_of_scope(path),
    }
}

/// Shared across attempts so builds stay warm, and outside every snapshot so commands never dirty one.
fn cargo_target_dir(snapshot_root: &Path) -> PathBuf {
    let parent = snapshot_root.parent().unwrap_or(snapshot_root);
    parent.join("target")
}

fn run_command(command: &VerifyCommand, dir: &Path, target_dir: &Path) -> bool {
    let Some((program, args)) = command.argv.split_first() else {
        return false;
    };
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .envs(command.env.iter().map(|(key, value)| (key, value)))
        .env("CARGO_TARGET_DIR", target_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

struct ManifestSink<'a> {
    spool: &'a mut Spool,
    scope: &'a PathScope,
    failed: Vec<FailedEntry>,
    failed_total: u64,
    io_error: Option<io::Error>,
}

impl DiffSink for ManifestSink<'_> {
    fn on_raw_entry(&mut self, entry: &RawEntry) -> Result<(), VerifyAbort> {
        for path in [&entry.src_path, &entry.dst_path] {
            if !path.is_empty() && !self.scope.allows(path) {
                return Err(VerifyAbort::OutOfScope(path.clone()));
            }
        }
        Ok(())
    }

    fn on_added(&mut self, _path: &str, _bytes: &[u8]) {}

    fn on_entry(&mut self, entry: v1::VerificationEntry) -> Result<(), VerifyAbort> {
        let status = entry.status();
        if !matches!(status, EntryStatus::Passed | EntryStatus::MetadataChanged) {
            self.failed_total += 1;
            if self.failed.len() < MAX_FAILED_ENTRIES {
                self.failed.push(FailedEntry {
                    path: entry.path.clone(),
                    change_kind: entry.change_kind.clone(),
                    old_mode: entry.old_mode.clone(),
                    new_mode: entry.new_mode.clone(),
                    status: status as i32,
                    reason: entry.reason.clone(),
                });
            }
        }
        let line = json!({
            "path": entry.path,
            "old_mode": entry.old_mode,
            "new_mode": entry.new_mode,
            "change_kind": entry.change_kind,
            "status": status.as_str_name(),
            "reason": entry.reason,
        });
        self.spool.line(&line).map_err(|error| {
            self.io_error = Some(error);
            VerifyAbort::Status(EntryStatus::DiffUnavailable)
        })
    }
}

fn spool_path(manifest_root: &Path, attempt_id: &str) -> PathBuf {
    manifest_root
        .join("spool")
        .join(format!("{attempt_id}.jsonl"))
}

/// Append-only manifest spool, ~200 B per entry on disk and a fixed buffer in RAM.
struct Spool {
    dir: PathBuf,
    out: BufWriter<File>,
}

impl Spool {
    fn create(manifest_root: &Path, attempt_id: &str) -> io::Result<Self> {
        let path = spool_path(manifest_root, attempt_id);
        let dir = path.parent().unwrap_or(manifest_root).to_owned();
        durable_dir(&dir)?;
        Ok(Self {
            dir,
            out: BufWriter::new(
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)?,
            ),
        })
    }

    fn line<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        serde_json::to_writer(&mut self.out, value)?;
        self.out.write_all(b"\n")
    }

    fn position(&mut self) -> io::Result<u64> {
        self.out.flush()?;
        self.out.get_mut().stream_position()
    }

    fn rewind(&mut self, position: u64) -> io::Result<()> {
        self.out.flush()?;
        let file = self.out.get_mut();
        file.set_len(position)?;
        file.seek(SeekFrom::Start(position)).map(drop)
    }

    /// Flushes and fsyncs the spool, then hashes it: `(sha256:<hex>, size)`.
    fn seal(self) -> io::Result<(String, u64)> {
        let mut file = self.out.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        sync_dir(&self.dir)?;
        file.seek(SeekFrom::Start(0))?;
        digest_reader(file)
    }
}

/// Renames a sealed spool into `<manifest_root>/sha256/<hex>` and fsyncs the directory; idempotent.
fn publish_manifest(config: &VerifyConfig, attempt_id: &str, digest: &str) -> io::Result<()> {
    let (_, manifest_root) = roots(config)?;
    let target = manifest_path(config, digest)?;
    let spool = spool_path(manifest_root, attempt_id);
    let dir = target.parent().unwrap_or(manifest_root);
    durable_dir(dir)?;
    if !(present(&target)? && !present(&spool)?) {
        if injected_publish_fault(attempt_id) {
            return Err(io::Error::other("injected publish fault"));
        }
        fs::rename(&spool, &target)?;
    }
    sync_dir(dir)?;
    sync_dir(spool.parent().unwrap_or(manifest_root))
}

thread_local! {
    static DIR_SYNCS: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
}

impl VerifyConfig {
    /// Test seam: runs `work` on this thread and returns every directory it fsynced, in order.
    #[doc(hidden)]
    pub fn dir_syncs_of<T>(work: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
        let previous = DIR_SYNCS.replace(Some(Vec::new()));
        let value = work();
        (value, DIR_SYNCS.replace(previous).unwrap_or_default())
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()?;
    DIR_SYNCS.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push(dir.to_owned());
        }
    });
    Ok(())
}

/// Existence that fails closed: only `NotFound` means absent, any other metadata error propagates.
fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Creates `dir` and each missing ancestor below the first existing one, fsyncing every new directory and its parent.
fn durable_dir(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = dir;
    while !present(cursor)? {
        missing.push(cursor);
        cursor = parent_dir(cursor);
    }
    if missing.is_empty() {
        sync_dir(dir)?;
        return sync_dir(parent_dir(dir));
    }
    for new in missing.into_iter().rev() {
        match fs::create_dir(new) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        sync_dir(new)?;
        sync_dir(parent_dir(new))?;
    }
    Ok(())
}

#[cfg(test)]
static PUBLISH_FAULTS: Mutex<std::collections::BTreeMap<String, u32>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
fn injected_publish_fault(attempt_id: &str) -> bool {
    let mut faults = PUBLISH_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match faults.get_mut(attempt_id) {
        Some(left) if *left > 0 => {
            *left -= 1;
            true
        }
        _ => false,
    }
}

#[cfg(not(test))]
fn injected_publish_fault(_attempt_id: &str) -> bool {
    false
}

#[cfg(test)]
static RECOVERY_EVENTS: Mutex<Vec<(String, &'static str)>> = Mutex::new(Vec::new());

fn record_recovery(_attempt_id: &str, _event: &'static str) {
    #[cfg(test)]
    RECOVERY_EVENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((_attempt_id.to_owned(), _event));
}

fn digest_reader(mut reader: impl Read) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((format!("sha256:{}", hex::encode(hasher.finalize())), size))
}

fn digest_file(path: &Path) -> io::Result<(String, u64)> {
    digest_reader(File::open(path)?)
}

/// The fsynced `attempt → outcome + digest` journal, written before the manifest is published.
fn journal_path(config: &VerifyConfig, attempt_id: &str) -> io::Result<PathBuf> {
    let (_, manifest_root) = roots(config)?;
    Ok(manifest_root
        .join("attempts")
        .join(format!("{attempt_id}.json")))
}

/// temp → fsync → rename → fsync the directory.
fn write_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "journal has no parent"))?;
    durable_dir(dir)?;
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    sync_dir(dir)
}

/// The journaled outcome (finishing an interrupted publish); `Ok(None)` only when no usable result exists, any I/O error is `Err` so the claim is kept.
fn read_journal(config: &VerifyConfig, attempt_id: &str) -> io::Result<Option<AttemptOutcome>> {
    let bytes = match fs::read(journal_path(config, attempt_id)?) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(outcome) = serde_json::from_slice::<AttemptOutcome>(&bytes)
        .ok()
        .filter(|outcome| outcome.attempt_id == attempt_id)
    else {
        return Ok(None);
    };
    let sealed = (outcome.manifest.digest.clone(), outcome.manifest.size_bytes);
    let path = manifest_path(config, &outcome.manifest.digest)?;
    if !present(&path)? {
        let spool = spool_path(roots(config)?.1, attempt_id);
        match digest_file(&spool) {
            Ok(found) if found == sealed => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    publish_manifest(config, attempt_id, &outcome.manifest.digest)?;
    let intact = digest_file(&path)? == sealed
        && super::read_manifest_counts(config, &outcome.manifest.digest)?
            == outcome.manifest.counts;
    Ok(intact.then_some(outcome))
}

fn git_ok(dir: &Path, home: &Path, args: &[&OsStr]) -> bool {
    pinned_git(dir, home)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Resolves a full SHA to the same commit id, or `None`; replace refs never redirect it.
fn resolve_commit(repo: &Path, home: &Path, rev: &str) -> Option<String> {
    let output = pinned_git(repo, home)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{rev}^{{commit}}"))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let sha = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && git::is_sha_pair(&sha, &sha)).then_some(sha)
}

/// A detached worktree at the attested head; removed (and pruned) on drop, whatever happened.
struct Snapshot<'a> {
    repo: &'a Path,
    home: &'a Path,
    dir: PathBuf,
}

impl Snapshot<'_> {
    fn add(&self, head: &str) -> io::Result<()> {
        if let Some(parent) = self.dir.parent() {
            fs::create_dir_all(parent)?;
        }
        let args: [&OsStr; 7] = [
            "-c".as_ref(),
            "core.hooksPath=/dev/null".as_ref(),
            "worktree".as_ref(),
            "add".as_ref(),
            "--detach".as_ref(),
            self.dir.as_os_str(),
            head.as_ref(),
        ];
        if git_ok(self.repo, self.home, &args) {
            Ok(())
        } else {
            Err(io::Error::other("git worktree add failed"))
        }
    }

    /// `rev-parse HEAD == head` and an empty `status --porcelain=v2 -z --untracked-files=all`.
    fn pristine(&self, head: &str) -> bool {
        resolve_commit(&self.dir, self.home, "HEAD").as_deref() == Some(head)
            && status_is_clean(&self.dir, self.home)
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        remove_worktree(self.repo, self.home, &self.dir);
    }
}

fn remove_worktree(repo: &Path, home: &Path, dir: &Path) {
    let _ = git_ok(
        repo,
        home,
        &[
            "worktree".as_ref(),
            "remove".as_ref(),
            "--force".as_ref(),
            dir.as_os_str(),
        ],
    );
    let _ = git_ok(repo, home, &["worktree".as_ref(), "prune".as_ref()]);
    let _ = fs::remove_dir_all(dir);
}

/// Reads at most one byte of status output, so a heavily mutated tree costs nothing to reject.
fn status_is_clean(dir: &Path, home: &Path) -> bool {
    let Ok(mut child) = pinned_git(dir, home)
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=all"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let mut first = [0u8; 1];
    let empty = child
        .stdout
        .take()
        .is_some_and(|mut stdout| matches!(stdout.read(&mut first), Ok(0)));
    if !empty {
        let _ = child.kill();
    }
    child.wait().is_ok_and(|status| status.success()) && empty
}

/// A claimed intent no executor in this process owns: the previous process died holding it.
struct Stranded {
    attempt_id: String,
    lane_id: String,
    claim_generation: u64,
    repo_root: Option<String>,
}

/// Re-attaches journaled outcomes of stranded claims (no rerun), cleans and re-queues the rest, then sweeps orphans.
pub(crate) async fn recover(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    now: DateTime<Utc>,
) -> Result<(), Status> {
    let Some(config) = config.resolved(daemon.state_dir()) else {
        return Ok(());
    };
    let _single_flight = RECOVERY.lock().await;
    let stranded = daemon.host(stranded_claims).await?.map_err(issue_status)?;
    for claim in stranded {
        let journaled = {
            let (config, attempt_id) = (config.clone(), claim.attempt_id.clone());
            tokio::task::spawn_blocking(move || read_journal(&config, &attempt_id))
                .await
                .map_err(|error| Status::internal(format!("verify recovery failed: {error}")))?
        };
        let journaled = match journaled {
            Ok(journaled) => journaled,
            Err(error) => {
                tracing::warn!(attempt_id = %claim.attempt_id, %error, "verify journal unreadable; claim kept for the next pass");
                continue;
            }
        };
        if let Some(outcome) = journaled {
            settle_outcome(
                daemon,
                &config,
                &claim.lane_id,
                claim.claim_generation,
                &outcome,
            )
            .await?;
            continue;
        }
        {
            let config = config.clone();
            let (attempt_id, repo_root) = (claim.attempt_id.clone(), claim.repo_root.clone());
            tokio::task::spawn_blocking(move || clean_attempt(&config, &attempt_id, repo_root))
                .await
                .map_err(|error| Status::internal(format!("verify recovery failed: {error}")))?;
        }
        let (key, generation) = (intent_key(&claim.attempt_id), claim.claim_generation);
        let requeued = daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE outbox SET state = 'pending' WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
                        params![key, generation as i64],
                    )
                    .map_err(sql_error)
            })
            .await?
            .map_err(issue_status)?;
        if requeued == 1 {
            record_recovery(&claim.attempt_id, "requeue");
        }
        wake();
    }
    let referenced: BTreeSet<String> = daemon.read(|state| {
        state
            .rows::<v1::Artifact>()
            .values()
            .filter(|artifact| artifact.media_type == MANIFEST_MEDIA_TYPE)
            .map(|artifact| artifact.digest.clone())
            .collect()
    });
    let repos: Vec<String> = crate::internal::store(daemon)
        .read_sql(|sql| {
            let mut statement = sql.prepare("SELECT repo_root FROM project_repo_bindings")?;
            let roots = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok(roots)
        })
        .await?;
    let claimed: BTreeSet<String> = crate::internal::store(daemon)
        .read_sql(|sql| {
            let mut statement =
                sql.prepare("SELECT intent_key FROM outbox WHERE kind = ?1 AND state = 'claimed'")?;
            let keys = statement
                .query_map(params![VERIFY_KIND], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(keys
                .iter()
                .filter_map(|key| attempt_of(key))
                .map(str::to_owned)
                .collect())
        })
        .await?;
    tokio::task::spawn_blocking(move || {
        sweep_files(&config, &referenced, &claimed, &repos, now, &mut || {})
    })
    .await
    .map_err(|error| Status::internal(format!("verify sweep failed: {error}")))?;
    Ok(())
}

fn stranded_claims(tx: &mut Tx) -> Result<Vec<Stranded>, Rejection> {
    let mut statement = tx
        .sql
        .prepare("SELECT intent_key, target_id FROM outbox WHERE kind = ?1 AND state = 'claimed'")
        .map_err(sql_error)?;
    let rows = statement
        .query_map(params![VERIFY_KIND], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    drop(statement);
    let flying = in_flight();
    let mut stranded = Vec::new();
    for (key, lane_id) in rows {
        let Some(attempt_id) = attempt_of(&key).filter(|attempt| !flying.contains(*attempt)) else {
            continue;
        };
        let Some(row) = attempt_row(tx, attempt_id)? else {
            continue;
        };
        stranded.push(Stranded {
            attempt_id: attempt_id.to_owned(),
            lane_id,
            claim_generation: row.claim_generation,
            repo_root: row.binding.repo_root,
        });
    }
    Ok(stranded)
}

/// Removes a stranded attempt's spool, journal and snapshot checkout before its intent is re-queued.
fn clean_attempt(config: &VerifyConfig, attempt_id: &str, repo_root: Option<String>) {
    let Ok((snapshot_root, manifest_root)) = roots(config) else {
        return;
    };
    record_recovery(attempt_id, "clean");
    let _ = fs::remove_file(spool_path(manifest_root, attempt_id));
    if let Ok(journal) = journal_path(config, attempt_id) {
        let _ = fs::remove_file(journal);
    }
    let dir = snapshot_root.join(attempt_id);
    match (repo_root, TempHome::new()) {
        (Some(repo), Ok(home)) => remove_worktree(Path::new(&repo), home.path(), &dir),
        _ => {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// The sweep's referenced set, held under the `IN_FLIGHT` lock every claim registers under, so nothing live is declared orphaned.
struct Live<'a> {
    flying: std::sync::MutexGuard<'static, BTreeSet<String>>,
    claimed: &'a BTreeSet<String>,
}

impl Live<'_> {
    /// Executing here or claimed in the ledger: its spool, snapshot and journal stay.
    fn holds(&self, attempt_id: &str) -> bool {
        self.flying.contains(attempt_id) || self.claimed.contains(attempt_id)
    }

    /// Settled manifests plus every digest a surviving (unsettled) journal names; `None` skips GC when a journal is unreadable.
    fn digests(&self, journals: &Path, settled: &BTreeSet<String>) -> Option<BTreeSet<String>> {
        let mut kept = settled.clone();
        for path in dir_entries(journals) {
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            if let Ok(outcome) = serde_json::from_slice::<AttemptOutcome>(&bytes) {
                kept.insert(outcome.manifest.digest);
            }
        }
        Some(kept)
    }
}

/// Removes files of attempts no `Live` set holds, deciding everything under the claim lock; snapshots move to `.trash` under it and are deleted after.
fn sweep_files(
    config: &VerifyConfig,
    referenced: &BTreeSet<String>,
    claimed: &BTreeSet<String>,
    repos: &[String],
    now: DateTime<Utc>,
    after_listing: &mut dyn FnMut(),
) {
    let Ok((snapshot_root, manifest_root)) = roots(config) else {
        return;
    };
    let cutoff = now - chrono::TimeDelta::hours(ORPHAN_AGE_HOURS);
    let older = |path: &Path| {
        fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| DateTime::<Utc>::from(modified) < cutoff)
    };
    let stem = |path: &Path| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned()
    };
    let trash = snapshot_root.join(TRASH_DIR);
    let spools = dir_entries(&manifest_root.join("spool"));
    let snapshots = dir_entries(snapshot_root);
    after_listing();
    {
        let live = Live {
            flying: in_flight(),
            claimed,
        };
        for path in spools {
            let attempt_id = stem(&path);
            let journaled = journal_path(config, &attempt_id)
                .and_then(|journal| present(&journal))
                .unwrap_or(true);
            if !live.holds(&attempt_id) && !journaled {
                let _ = fs::remove_file(&path);
            }
        }
        for path in snapshots {
            if path != trash && !live.holds(&stem(&path)) {
                let _ = fs::create_dir_all(&trash);
                let _ = fs::rename(&path, trash.join(uuid::Uuid::now_v7().to_string()));
            }
        }
        let journals = manifest_root.join("attempts");
        for path in dir_entries(&journals) {
            if !live.holds(&stem(&path)) && older(&path) {
                let _ = fs::remove_file(&path);
            }
        }
        if let Some(kept) = live.digests(&journals, referenced) {
            for path in dir_entries(&manifest_root.join("sha256")) {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if !kept.contains(&format!("sha256:{name}")) && older(&path) {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    let _ = fs::remove_dir_all(&trash);
    if let Ok(home) = TempHome::new() {
        for repo in repos {
            let _ = git_ok(
                Path::new(repo),
                home.path(),
                &["worktree".as_ref(), "prune".as_ref()],
            );
        }
    }
}

fn dir_entries(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{Actor, DaemonConfig};
    use crate::plan_engine::verify::{
        plan_verify_lane, read_manifest_counts, settle_attempt, sweep_orphans,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("akort-verify-{label}-{}", uuid::Uuid::now_v7()));
            fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sh_git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    fn commit_all(repo: &Path, message: &str) -> String {
        sh_git(repo, &["add", "-A"]);
        sh_git(repo, &["commit", "-q", "-m", message]);
        sh_git(repo, &["rev-parse", "HEAD"])
    }

    /// base: `a.txt` (6 lines); head: renamed to `b.txt` with one line edited.
    fn rename_repo(root: &Path) -> (PathBuf, String, String) {
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        sh_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "one\ntwo\nthree\nfour\nfive\nsix\n").expect("write");
        let base = commit_all(&repo, "base");
        fs::remove_file(repo.join("a.txt")).expect("rm");
        fs::write(repo.join("b.txt"), "one\ntwo\nTHREE\nfour\nfive\nsix\n").expect("write");
        let head = commit_all(&repo, "head");
        (repo, base, head)
    }

    fn config(root: &Path) -> VerifyConfig {
        VerifyConfig {
            snapshot_root: Some(root.join("verify/wt")),
            manifest_root: Some(root.join("verify/manifests")),
            ..VerifyConfig::default()
        }
    }

    fn spec(repo: &Path, base: &str, head: &str) -> AttemptSpec {
        AttemptSpec {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            repo: Some(repo.to_owned()),
            base: base.to_owned(),
            head: head.to_owned(),
            scope: PathScope::Unrestricted,
            commands: Vec::new(),
            budget: None,
        }
    }

    fn shell(script: &str) -> VerifyCommand {
        VerifyCommand {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: Vec::new(),
        }
    }

    fn manifest_lines(config: &VerifyConfig, outcome: &AttemptOutcome) -> Vec<serde_json::Value> {
        let path = manifest_path(config, &outcome.manifest.digest).expect("path");
        fs::read_to_string(path)
            .expect("manifest")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect()
    }

    #[test]
    fn rename_with_one_line_edit_passes_and_persists_a_durable_manifest() {
        let root = TempDir::new("rename");
        let (repo, base, head) = rename_repo(&root.0);
        let config = config(&root.0);
        let spec = spec(&repo, &base, &head);
        let outcome = run_attempt(&spec, &config).expect("attempt");
        assert!(outcome.passed, "{outcome:?}");
        let counts = DiffCounts {
            files: 1,
            added: 1,
            removed: 1,
        };
        assert_eq!(outcome.manifest.counts, counts);
        assert_eq!(
            read_manifest_counts(&config, &outcome.manifest.digest).expect("counts"),
            counts
        );
        let lines = manifest_lines(&config, &outcome);
        assert_eq!(lines.len(), 4, "header, one entry, outcome, counts");
        assert_eq!(lines[1]["change_kind"], "R");
        assert_eq!(lines[1]["path"], "b.txt");
        assert_eq!(
            read_journal(&config, &spec.attempt_id).expect("journal"),
            Some(outcome)
        );
        assert!(
            !root.0.join("verify/wt").join(&spec.attempt_id).exists(),
            "snapshot removed"
        );
        assert!(
            dir_entries(&root.0.join("verify/manifests/spool")).is_empty(),
            "spool renamed away"
        );
        assert!(
            sh_git(&repo, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|l| l.starts_with("worktree "))
                .count()
                == 1
        );
    }

    #[test]
    fn grant_check_covers_both_rename_paths_and_discards_entries() {
        let root = TempDir::new("scope");
        let (repo, base, head) = rename_repo(&root.0);
        let config = config(&root.0);
        let only_dst = AttemptSpec {
            scope: PathScope::Granted(BTreeSet::from(["b.txt".to_owned()])),
            ..spec(&repo, &base, &head)
        };
        let outcome = run_attempt(&only_dst, &config).expect("attempt");
        assert!(!outcome.passed);
        assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:a.txt"));
        assert_eq!(outcome.manifest.counts, DiffCounts::default());
        assert_eq!(
            manifest_lines(&config, &outcome).len(),
            3,
            "no entries survive an abort"
        );
        let both = AttemptSpec {
            scope: PathScope::Granted(BTreeSet::from(["a.txt".to_owned(), "b.txt".to_owned()])),
            ..spec(&repo, &base, &head)
        };
        assert!(run_attempt(&both, &config).expect("attempt").passed);
    }

    #[test]
    fn commands_run_in_the_snapshot_and_mutations_fail_the_attempt() {
        let root = TempDir::new("mutate");
        let (repo, base, head) = rename_repo(&root.0);
        let config = config(&root.0);
        let outside_target = AttemptSpec {
            commands: vec![shell(
                r#"test -f b.txt && test -n "$CARGO_TARGET_DIR" && case "$CARGO_TARGET_DIR" in "$PWD"*) exit 1;; esac"#,
            )],
            ..spec(&repo, &base, &head)
        };
        let clean = run_attempt(&outside_target, &config).expect("attempt");
        assert!(clean.passed, "{clean:?}");
        for script in [
            "echo x >> b.txt",
            "touch untracked.txt",
            "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m x",
        ] {
            let mutating = AttemptSpec {
                commands: vec![shell(script)],
                ..spec(&repo, &base, &head)
            };
            let outcome = run_attempt(&mutating, &config).expect("attempt");
            assert_eq!(
                outcome.reason.as_deref(),
                Some(SNAPSHOT_MUTATED),
                "{script}"
            );
            assert!(!outcome.passed);
        }
        assert_eq!(
            sh_git(&repo, &["status", "--porcelain"]),
            "",
            "the bound repo is never touched"
        );
        let failing = AttemptSpec {
            commands: vec![shell("exit 3")],
            ..spec(&repo, &base, &head)
        };
        assert_eq!(
            run_attempt(&failing, &config)
                .expect("attempt")
                .reason
                .as_deref(),
            Some("COMMAND_FAILED:0")
        );
    }

    #[test]
    fn failed_entries_keep_the_first_twenty_and_count_all() {
        let root = TempDir::new("failed");
        let repo = root.0.join("repo");
        fs::create_dir_all(&repo).expect("repo");
        sh_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("keep.txt"), "keep\n").expect("write");
        let base = commit_all(&repo, "base");
        for i in 0..25 {
            fs::write(
                repo.join(format!("c{i:02}.txt")),
                "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> x\n",
            )
            .expect("write");
        }
        let head = commit_all(&repo, "head");
        let config = config(&root.0);
        let outcome = run_attempt(&spec(&repo, &base, &head), &config).expect("attempt");
        assert_eq!(outcome.reason.as_deref(), Some(FAILED_ENTRIES));
        assert_eq!(outcome.failed_entries_total, 25);
        assert_eq!(outcome.failed_entries.len(), MAX_FAILED_ENTRIES);
        assert_eq!(outcome.failed_entries[0].path, "c00.txt");
        assert_eq!(outcome.failed_entries[0].status, EntryStatus::Failed as i32);
        assert_eq!(
            manifest_lines(&config, &outcome).len(),
            25 + 3,
            "every entry is spooled to disk"
        );
    }

    #[test]
    fn unbound_repo_and_budget_fail_closed() {
        let root = TempDir::new("closed");
        let (repo, base, head) = rename_repo(&root.0);
        let config = config(&root.0);
        let unbound = AttemptSpec {
            repo: None,
            ..spec(&repo, &base, &head)
        };
        assert_eq!(
            run_attempt(&unbound, &config)
                .expect("attempt")
                .reason
                .as_deref(),
            Some(REPO_UNBOUND)
        );
        let bloated = AttemptSpec {
            budget: Some(DiffBudget {
                max_files: 1,
                max_added: 0,
            }),
            ..spec(&repo, &base, &head)
        };
        assert_eq!(
            run_attempt(&bloated, &config)
                .expect("attempt")
                .reason
                .as_deref(),
            Some(BUDGET_EXCEEDED)
        );
        let unknown = spec(&repo, &base, "no-such-rev");
        assert_eq!(
            run_attempt(&unknown, &config)
                .expect("attempt")
                .reason
                .as_deref(),
            Some(DIFF_UNAVAILABLE)
        );
    }

    const LANE: &str = "lane-verify";
    const REPO_ID: &str = "repo-verify";

    /// A daemon with mission → project → repo binding, the lane, and FileLocks on both rename paths.
    async fn verify_daemon(
        root: &Path,
        repo: &Path,
        exclusive_resource: Option<&str>,
    ) -> Arc<AkortDaemon> {
        let daemon = AkortDaemon::open(DaemonConfig::new(root.join("state"))).expect("open daemon");
        let (repo, resource) = (
            repo.display().to_string(),
            exclusive_resource.map(str::to_owned),
        );
        daemon
            .host(move |tx| {
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", "mission-verify", 1)),
                    project_id: "project-verify".into(),
                    ..Default::default()
                });
                tx.internal().missions.insert(
                    "mission-verify".into(),
                    crate::state::MissionMeta {
                        owner_epoch: 1,
                        ..Default::default()
                    },
                );
                tx.sql
                    .execute(
                        "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES ('project-verify', ?1, 'now')",
                        params![repo],
                    )
                    .map_err(sql_error)?;
                crate::plan_engine::add_node(
                    tx,
                    "mission-verify",
                    REPO_ID,
                    v1::PlanNode {
                        id: LANE.into(),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        exclusive_resource: resource,
                        ..Default::default()
                    },
                )?;
                for path in ["a.txt", "b.txt"] {
                    tx.put(v1::FileLock {
                        r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:{path}"), 1)),
                        repo_id: REPO_ID.into(),
                        canonical_path: path.into(),
                        holder_lane_id: LANE.into(),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        daemon
    }

    fn verify_request(daemon: &AkortDaemon, base: &str, head: &str) -> v1::PlanVerifyLaneRequest {
        v1::PlanVerifyLaneRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: uuid::Uuid::now_v7().to_string(),
                target: Some(v1::Target {
                    environment_id: daemon.environment_id().to_owned(),
                    node_id: Some(LANE.into()),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: Actor::owner().device,
            }),
            baseline_ref: Some(v1::Ref {
                kind: "baselines".into(),
                id: base.into(),
                ..Default::default()
            }),
            head_sha: head.into(),
        }
    }

    async fn verify(daemon: &AkortDaemon, base: &str, head: &str) -> String {
        let receipt = daemon
            .submit(&Actor::owner(), verify_request(daemon, base, head))
            .await
            .expect("submit");
        assert!(receipt.issue.is_none(), "{receipt:?}");
        receipt.result.expect("attestation ref").id
    }

    fn attestation(daemon: &AkortDaemon) -> crate::state::Attestation {
        daemon.read(|state| {
            state.internal.nodes[LANE]
                .attestation
                .clone()
                .expect("attestation")
        })
    }

    fn evidence_revision(daemon: &AkortDaemon) -> u64 {
        daemon.read(|state| {
            state
                .get::<v1::PlanNode>(LANE)
                .expect("node")
                .evidence_revision
        })
    }

    async fn outbox_state(daemon: &AkortDaemon, attempt_id: &str) -> String {
        let key = intent_key(attempt_id);
        daemon
            .store
            .read_sql(move |sql| {
                Ok(sql.query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1",
                    params![key],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("outbox row")
    }

    #[tokio::test]
    async fn attempts_bind_the_tuple_and_settle_strictly_by_attempt_id() {
        let root = TempDir::new("tuple");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let first = verify(&daemon, &base, &head).await;
        let bound = attestation(&daemon);
        assert_eq!(bound.attempt_id, first);
        assert_eq!(
            (
                bound.head_sha.as_str(),
                bound.baseline_id.as_str(),
                bound.repo_id.as_str()
            ),
            (head.as_str(), base.as_str(), REPO_ID)
        );
        assert_eq!(bound.policy_hash, super::super::policy_hash(None));
        assert_eq!(bound.commands_hash, super::super::commands_hash(&[]));
        assert_eq!(
            (bound.evidence_revision, evidence_revision(&daemon)),
            (1, 1)
        );

        let retry = verify(&daemon, &base, &head).await;
        assert_ne!(retry, first, "a same-SHA retry mints a new attempt");
        assert_eq!(
            evidence_revision(&daemon),
            1,
            "same head, grant and policy keep evidence_revision"
        );
        assert_eq!(
            outbox_state(&daemon, &first).await,
            "done",
            "the superseded intent is retired"
        );
        let (lane, stale) = (LANE.to_owned(), first.clone());
        let rejected = daemon
            .host(move |tx| settle_attempt(tx, &lane, &stale, true))
            .await
            .expect("host");
        assert_eq!(
            rejected.expect_err("stale").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        let unknown = daemon
            .host(|tx| settle_attempt(tx, LANE, "unknown", true))
            .await
            .expect("host");
        assert_eq!(
            unknown.expect_err("unknown").code(),
            Some(v1::IssueCode::StaleTurn)
        );

        let config = config(&root.0);
        let outcome = run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .expect("claimed");
        assert_eq!(outcome.attempt_id, retry);
        let settled = attestation(&daemon);
        assert_eq!(settled.passed, Some(true));
        assert_eq!(
            settled.diffstat,
            Some(DiffCounts {
                files: 1,
                added: 1,
                removed: 1
            })
        );
        assert_eq!(
            (settled.failed_entries.len(), settled.failed_entries_total),
            (0, 0)
        );
        assert_eq!(settled.artifact_ref.as_deref(), Some(retry.as_str()));
        let artifact = daemon
            .read(|state| state.get::<v1::Artifact>(&retry).cloned())
            .expect("artifact");
        assert_eq!(
            (artifact.digest, artifact.media_type.as_str()),
            (outcome.manifest.digest, MANIFEST_MEDIA_TYPE)
        );
        assert_eq!(outbox_state(&daemon, &retry).await, "done");
        assert!(
            run_one(&daemon, &config, StopAt::Settled)
                .await
                .expect("idle")
                .is_none()
        );

        let (_, _, next_head) = {
            fs::write(repo.join("b.txt"), "one\ntwo\nTHREE\nfour\nfive\nSIX\n").expect("write");
            (0, 0, commit_all(&repo, "next"))
        };
        verify(&daemon, &base, &next_head).await;
        assert_eq!(
            evidence_revision(&daemon),
            2,
            "a head change bumps evidence_revision"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn crash_after_manifest_fsync_is_reattached_by_recovery() {
        let root = TempDir::new("crash");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let attempt = verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &config, StopAt::ManifestDurable)
            .await
            .expect("run")
            .expect("claimed");
        assert_eq!(outbox_state(&daemon, &attempt).await, "claimed");
        assert_eq!(
            attestation(&daemon).passed,
            None,
            "nothing committed before the crash"
        );

        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("sweep");
        let settled = attestation(&daemon);
        assert_eq!(settled.passed, Some(true));
        assert_eq!(settled.diffstat, Some(outcome.manifest.counts));
        assert_eq!(outbox_state(&daemon, &attempt).await, "done");
        assert!(
            read_journal(&config, &attempt).expect("journal").is_none(),
            "journal consumed"
        );
        assert!(
            manifest_path(&config, &outcome.manifest.digest)
                .expect("path")
                .exists(),
            "referenced manifest kept"
        );

        let later = daemon.now() + chrono::TimeDelta::hours(25);
        sweep_orphans(&daemon, &config, later).await.expect("sweep");
        assert!(
            manifest_path(&config, &outcome.manifest.digest)
                .expect("path")
                .exists(),
            "referenced manifest survives 24 h"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn crash_before_the_manifest_requeues_and_sweeps_leftovers() {
        let root = TempDir::new("requeue");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let attempt = verify(&daemon, &base, &head).await;
        let claim = daemon
            .host(claim_next)
            .await
            .expect("host")
            .expect("claim")
            .expect("pending");
        assert_eq!(
            claim.spec.scope,
            PathScope::Granted(BTreeSet::from(["a.txt".to_owned(), "b.txt".to_owned()]))
        );
        assert_eq!(claim.spec.repo.as_deref(), Some(repo.as_path()));
        in_flight().remove(&attempt);
        let leftover = root.0.join("verify/wt").join(&attempt);
        fs::create_dir_all(&leftover).expect("leftover snapshot");
        let spool = root.0.join("verify/manifests/spool");
        fs::create_dir_all(&spool).expect("spool dir");
        fs::write(spool.join(format!("{attempt}.jsonl")), "{}\n").expect("partial spool");
        let orphan = root.0.join("verify/manifests/sha256").join("0".repeat(64));
        fs::create_dir_all(orphan.parent().expect("parent")).expect("sha dir");
        fs::write(&orphan, "{}\n").expect("orphan manifest");

        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("sweep");
        assert_eq!(
            outbox_state(&daemon, &attempt).await,
            "pending",
            "no durable result: re-queued"
        );
        assert!(!leftover.exists() && dir_entries(&spool).is_empty());
        assert!(
            orphan.exists(),
            "unreferenced manifests wait out the 24 h grace"
        );
        sweep_orphans(
            &daemon,
            &config,
            daemon.now() + chrono::TimeDelta::hours(25),
        )
        .await
        .expect("sweep");
        assert!(!orphan.exists());

        let outcome = run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .expect("re-claimed");
        assert!(outcome.passed);
        assert_eq!(
            attestation(&daemon).claim_generation,
            2,
            "the re-run holds a newer claim"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn exclusive_resource_without_a_verify_lease_is_gate_blocked() {
        let root = TempDir::new("lease");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, Some("gpu")).await;
        let request = verify_request(&daemon, &base, &head);
        let decided = daemon
            .host(move |tx| plan_verify_lane(tx, &request).map(drop))
            .await
            .expect("host");
        assert_eq!(
            decided.expect_err("lease required").code(),
            Some(v1::IssueCode::GateBlocked)
        );
        daemon.shutdown();
    }

    fn settlement(outcome: &AttemptOutcome, claim_generation: u64) -> Settlement {
        Settlement {
            claim_generation,
            manifest: outcome.manifest.clone(),
            failed_entries: outcome.failed_entries.clone(),
            failed_entries_total: outcome.failed_entries_total,
        }
    }

    #[tokio::test]
    async fn a_settled_attempt_never_settles_again_on_any_path() {
        let root = TempDir::new("double");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let host_attempt = verify(&daemon, &base, &head).await;
        let attempt = host_attempt.clone();
        let first = daemon
            .host(move |tx| settle_attempt(tx, LANE, &attempt, false))
            .await
            .expect("host");
        assert!(first.is_ok(), "{first:?}");
        let attempt = host_attempt.clone();
        let second = daemon
            .host(move |tx| settle_attempt(tx, LANE, &attempt, true))
            .await
            .expect("host");
        assert_eq!(
            second.expect_err("double settle").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        assert_eq!(
            attestation(&daemon).passed,
            Some(false),
            "the first verdict stands"
        );

        let worker_attempt = verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &config, StopAt::ManifestDurable)
            .await
            .expect("run")
            .expect("claimed");
        let attempt = worker_attempt.clone();
        let host_first = daemon
            .host(move |tx| settle_attempt(tx, LANE, &attempt, false))
            .await
            .expect("host");
        assert!(host_first.is_ok());
        let (attempt, evidence) = (worker_attempt.clone(), settlement(&outcome, 1));
        let worker_late = daemon
            .host(move |tx| settle(tx, LANE, &attempt, true, Some(&evidence)))
            .await
            .expect("host");
        assert_eq!(
            worker_late.expect_err("worker after host").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("sweep");
        let settled = attestation(&daemon);
        assert_eq!(
            (settled.passed, settled.artifact_ref),
            (Some(false), None),
            "recovery cannot overwrite either"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_mission_handoff_or_rebinding_between_claim_and_settle_is_stale() {
        let root = TempDir::new("handoff");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let attempt = verify(&daemon, &base, &head).await;
        assert_eq!(
            attestation(&daemon).owner_epoch,
            1,
            "the mission epoch is bound, not the request's"
        );
        let outcome = run_one(&daemon, &config, StopAt::ManifestDurable)
            .await
            .expect("run")
            .expect("claimed");
        daemon
            .host(|tx| {
                tx.internal()
                    .missions
                    .get_mut("mission-verify")
                    .expect("mission")
                    .owner_epoch = 2;
                Ok(())
            })
            .await
            .expect("host")
            .expect("handoff");
        let (stale_attempt, evidence) = (attempt.clone(), settlement(&outcome, 1));
        let settled = daemon
            .host(move |tx| settle(tx, LANE, &stale_attempt, true, Some(&evidence)))
            .await
            .expect("host");
        assert_eq!(
            settled.expect_err("handoff").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        let host_attempt = attempt.clone();
        let host = daemon
            .host(move |tx| settle_attempt(tx, LANE, &host_attempt, true))
            .await
            .expect("host");
        assert_eq!(
            host.expect_err("handoff").code(),
            Some(v1::IssueCode::StaleTurn)
        );

        let rebound = verify(&daemon, &base, &head).await;
        daemon
            .host(|tx| {
                tx.sql
                    .execute("UPDATE project_repo_bindings SET repo_root = '/elsewhere' WHERE project_id = 'project-verify'", [])
                    .map_err(sql_error)
                    .map(drop)
            })
            .await
            .expect("host")
            .expect("rebind");
        let rebound_settle = daemon
            .host(move |tx| settle_attempt(tx, LANE, &rebound, true))
            .await
            .expect("host");
        assert_eq!(
            rebound_settle.expect_err("rebound").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        assert!(
            run_one(&daemon, &config, StopAt::Settled)
                .await
                .expect("run")
                .is_none(),
            "claim retires the stale intent"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn crash_between_journal_and_publish_settles_once_without_rerun() {
        let root = TempDir::new("journal");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let attempt = verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &config, StopAt::Journaled)
            .await
            .expect("run")
            .expect("claimed");
        let manifest = manifest_path(&config, &outcome.manifest.digest).expect("path");
        assert!(
            !manifest.exists(),
            "nothing published before the journal is durable and the crash hits"
        );
        assert!(journal_path(&config, &attempt).expect("journal").exists());

        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("sweep");
        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("second sweep is a no-op");
        let settled = attestation(&daemon);
        assert_eq!(settled.passed, Some(true));
        assert_eq!(
            settled.claim_generation, 1,
            "settled on the original claim: no rerun"
        );
        assert_eq!(settled.diffstat, Some(outcome.manifest.counts));
        assert!(manifest.exists(), "recovery finished the publish");
        assert_eq!(outbox_state(&daemon, &attempt).await, "done");
        assert!(
            run_one(&daemon, &config, StopAt::Settled)
                .await
                .expect("run")
                .is_none()
        );
        daemon.shutdown();
    }

    #[test]
    fn a_claim_registered_during_the_sweep_keeps_its_spool_and_snapshot() {
        let root = TempDir::new("interleave");
        let config = config(&root.0);
        let (snapshot_root, manifest_root) = roots(&config).expect("roots");
        let (live, dead) = (
            uuid::Uuid::now_v7().to_string(),
            uuid::Uuid::now_v7().to_string(),
        );
        for attempt in [&live, &dead] {
            fs::create_dir_all(snapshot_root.join(attempt)).expect("snapshot");
            let spool = spool_path(manifest_root, attempt);
            fs::create_dir_all(spool.parent().expect("dir")).expect("spool dir");
            fs::write(&spool, "{}\n").expect("spool");
        }
        let claimed = live.clone();
        sweep_files(
            &config,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &[],
            Utc::now(),
            &mut || {
                in_flight().insert(claimed.clone());
            },
        );
        assert!(snapshot_root.join(&live).exists() && spool_path(manifest_root, &live).exists());
        assert!(!snapshot_root.join(&dead).exists() && !spool_path(manifest_root, &dead).exists());
        assert!(!snapshot_root.join(TRASH_DIR).exists());
        in_flight().remove(&live);
    }

    async fn decide_state(
        daemon: &AkortDaemon,
    ) -> (String, Vec<u8>, Vec<(String, String, i64, Vec<u8>)>) {
        use prost::Message;
        let (meta, node) = daemon.read(|state| {
            (
                serde_json::to_string(&state.internal.nodes[LANE]).expect("meta"),
                state
                    .get::<v1::PlanNode>(LANE)
                    .expect("node")
                    .encode_to_vec(),
            )
        });
        let outbox = daemon
            .store
            .read_sql(|sql| {
                let mut statement = sql.prepare(
                    "SELECT intent_key, state, claim_generation, payload FROM outbox ORDER BY intent_key",
                )?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("outbox");
        (meta, node, outbox)
    }

    #[tokio::test]
    async fn a_decide_for_a_stale_pr_head_writes_nothing() {
        let root = TempDir::new("stale-decide");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let pr_head = head.clone();
        daemon
            .host(move |tx| {
                tx.put(v1::PullRequest {
                    r#ref: Some(tx.make_ref("prs", "pr-verify", 1)),
                    lane_id: LANE.into(),
                    head_sha: pr_head,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("link pr");
        verify(&daemon, &base, &head).await;
        let before = decide_state(&daemon).await;
        let receipt = daemon
            .submit(&Actor::owner(), verify_request(&daemon, &base, &base))
            .await
            .expect("submit");
        assert_eq!(
            receipt.issue.and_then(|issue| issue.code),
            Some(v1::IssueCode::StaleTurn as i32)
        );
        assert_eq!(
            decide_state(&daemon).await,
            before,
            "meta, attestation and outbox are byte-identical"
        );
        daemon.shutdown();
    }

    #[test]
    fn an_annotated_tag_id_is_not_a_commit() {
        let root = TempDir::new("tag");
        let (repo, base, head) = rename_repo(&root.0);
        sh_git(&repo, &["tag", "-a", "v1", "-m", "release", &head]);
        let tag = sh_git(&repo, &["rev-parse", "v1"]);
        assert_ne!(tag, head);
        let config = config(&root.0);
        for (b, h) in [(base.as_str(), tag.as_str()), (tag.as_str(), head.as_str())] {
            let outcome = run_attempt(&spec(&repo, b, h), &config).expect("attempt");
            assert_eq!(
                (outcome.passed, outcome.reason.as_deref()),
                (false, Some(NOT_A_COMMIT))
            );
        }
    }

    #[tokio::test]
    async fn a_failed_publish_keeps_the_claim_and_settles_once_on_retry() {
        let root = TempDir::new("publish-fault");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let attempt = verify(&daemon, &base, &head).await;
        PUBLISH_FAULTS
            .lock()
            .expect("faults")
            .insert(attempt.clone(), 2);
        run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect_err("publish fails");
        let (_, manifest_root) = roots(&config).expect("roots");
        for pass in 0..2 {
            assert_eq!(
                outbox_state(&daemon, &attempt).await,
                "claimed",
                "pass {pass}: claim kept"
            );
            assert!(
                spool_path(manifest_root, &attempt).exists(),
                "pass {pass}: spool kept"
            );
            assert!(
                journal_path(&config, &attempt).expect("journal").exists(),
                "pass {pass}: journal kept"
            );
            assert_eq!(attestation(&daemon).passed, None);
            sweep_orphans(&daemon, &config, daemon.now())
                .await
                .expect("sweep");
        }
        let settled = attestation(&daemon);
        assert_eq!(
            (settled.passed, settled.claim_generation),
            (Some(true), 1),
            "settled on the first claim: no rerun"
        );
        assert_eq!(outbox_state(&daemon, &attempt).await, "done");
        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("idle sweep");
        assert_eq!(attestation(&daemon), settled, "settled exactly once");
        assert!(
            run_one(&daemon, &config, StopAt::Settled)
                .await
                .expect("run")
                .is_none()
        );
        assert!(
            RECOVERY_EVENTS
                .lock()
                .expect("events")
                .iter()
                .all(|(id, _)| *id != attempt),
            "never cleaned or re-queued"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn overlapping_recoveries_clean_and_requeue_a_stranded_claim_once() {
        let root = TempDir::new("single-flight");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        let attempt = verify(&daemon, &base, &head).await;
        daemon
            .host(claim_next)
            .await
            .expect("host")
            .expect("claim")
            .expect("pending");
        in_flight().remove(&attempt);
        let (first, second) = tokio::join!(
            sweep_orphans(&daemon, &config, daemon.now()),
            sweep_orphans(&daemon, &config, daemon.now()),
        );
        first.expect("first");
        second.expect("second");
        let events: Vec<&'static str> = RECOVERY_EVENTS
            .lock()
            .expect("events")
            .iter()
            .filter(|(id, _)| *id == attempt)
            .map(|(_, event)| *event)
            .collect();
        assert_eq!(events, ["clean", "requeue"]);
        assert_eq!(outbox_state(&daemon, &attempt).await, "pending");
        daemon.shutdown();
    }

    #[test]
    fn folder_grant_allows_descendants_while_unmarked_file_grant_does_not() {
        let folder = PathScope::Granted(BTreeSet::from(["web/client.v2/".to_owned()]));
        assert!(folder.allows("web/client.v2/App.tsx"));
        assert!(folder.allows("web/client.v2/nested/Button.tsx"));
        assert!(folder.allows("./web/client.v2/App.tsx"));
        assert!(!folder.allows("web/client.v2"));
        assert!(!folder.allows("web/client.v20/App.tsx"));
        assert!(!folder.allows("web/other/App.tsx"));

        let unmarked = PathScope::Granted(BTreeSet::from(["web/client.v2".to_owned()]));
        assert!(unmarked.allows("web/client.v2"));
        assert!(
            !unmarked.allows("web/client.v2/App.tsx"),
            "unmarked web/client.v2 must NOT cover web/client.v2/App.tsx"
        );
    }

    #[tokio::test]
    async fn claim_next_preserves_trailing_slash_on_folder_grants_and_blocks_unmarked_descendant() {
        let root = TempDir::new("folder-grant-verify");
        let repo = root.0.join("repo");
        fs::create_dir_all(repo.join("web/client.v2")).expect("dir");
        sh_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("README.md"), "init\n").expect("readme");
        let base = commit_all(&repo, "base");
        fs::write(repo.join("web/client.v2/App.tsx"), "export const x = 1;\n").expect("app");
        let head = commit_all(&repo, "ui");

        let daemon = verify_daemon(&root.0, &repo, None).await;
        let cfg = config(&root.0);
        // Grant slash-marked folder `web/client.v2/`: claim_next must keep the trailing `/` and pass.
        daemon
            .host(|tx| {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:web/client.v2/"), 1)),
                    repo_id: REPO_ID.into(),
                    canonical_path: "web/client.v2/".into(),
                    holder_lane_id: LANE.into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("lock");
        let _attempt = verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &cfg, StopAt::Settled)
            .await
            .expect("run")
            .expect("outcome");
        assert!(outcome.passed, "folder grant should pass: {outcome:?}");
        daemon.shutdown();

        // Now repeat with unmarked `web/client.v2` (no trailing `/`): must reject `web/client.v2/App.tsx`.
        let root_unmarked = TempDir::new("unmarked-grant-verify");
        let daemon_unmarked = verify_daemon(&root_unmarked.0, &repo, None).await;
        let cfg_unmarked = config(&root_unmarked.0);
        daemon_unmarked
            .host(|tx| {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:web/client.v2"), 1)),
                    repo_id: REPO_ID.into(),
                    canonical_path: "web/client.v2".into(),
                    holder_lane_id: LANE.into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("lock");
        let _attempt2 = verify(&daemon_unmarked, &base, &head).await;
        let outcome2 = run_one(&daemon_unmarked, &cfg_unmarked, StopAt::Settled)
            .await
            .expect("run")
            .expect("outcome");
        assert!(!outcome2.passed, "unmarked file grant must not cover child");
        assert_eq!(
            outcome2.reason.as_deref(),
            Some("OUT_OF_SCOPE:web/client.v2/App.tsx")
        );
        daemon_unmarked.shutdown();
    }

    /// Records a live adoption of the lane by `owner` at `sha` with its stamp, as `AdoptAgent` does.
    async fn adopt(daemon: &AkortDaemon, owner: &str, sha: &str, dirty: &[&str]) {
        let (owner, sha) = (owner.to_owned(), sha.to_owned());
        let dirty: Vec<String> = dirty.iter().map(|path| (*path).to_owned()).collect();
        let live = daemon
            .host(move |tx| {
                let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
                node.owner = owner.clone();
                tx.put(node);
                tx.internal().node_design_adoption.insert(
                    LANE.into(),
                    crate::state::NodeDesignAdoption {
                        adopted_at_sha: Some(sha),
                        adopted_by: Some(owner),
                        dirty_snapshot: dirty,
                        ..Default::default()
                    },
                );
                tx.sql
                    .execute(
                        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, '1:')",
                        params![format!("adopt.owner_epoch.{LANE}")],
                    )
                    .map_err(sql_error)?;
                crate::plan_engine::has_live_adoption_with_stamp(
                    tx.state(),
                    tx.sql,
                    "mission-verify",
                    LANE,
                )
            })
            .await
            .expect("host")
            .expect("adopt");
        assert!(live, "the seeded adoption must be live with a valid stamp");
    }

    #[tokio::test]
    async fn a_baseline_disagreeing_with_the_adoption_sha_is_rejected() {
        let root = TempDir::new("adopt-baseline");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        adopt(&daemon, "agent-adopter", &base, &[]).await;
        let request = verify_request(&daemon, &head, &head);
        let decided = daemon
            .host(move |tx| plan_verify_lane(tx, &request).map(drop))
            .await
            .expect("host");
        assert_eq!(
            decided.expect_err("un-adopted baseline").code(),
            Some(v1::IssueCode::InvalidArgument)
        );
        let attempt = verify(&daemon, &base, &head).await;
        let row = daemon
            .host(move |tx| Ok(attempt_row(tx, &attempt)?.expect("row").binding))
            .await
            .expect("host")
            .expect("binding");
        assert_eq!(row.adopted_at_sha.as_deref(), Some(base.as_str()));
        daemon.shutdown();
    }

    #[tokio::test]
    async fn paths_dirty_at_adoption_are_not_out_of_scope_but_new_unowned_paths_are() {
        let root = TempDir::new("adopt-dirty");
        let repo = root.0.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        sh_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "one\n").expect("write");
        fs::write(repo.join("notes.txt"), "draft\n").expect("write");
        let base = commit_all(&repo, "base");
        fs::write(repo.join("a.txt"), "ONE\n").expect("write");
        fs::write(repo.join("notes.txt"), "draft two\n").expect("write");
        let head = commit_all(&repo, "own work plus preexisting notes");
        fs::write(repo.join("c.txt"), "new\n").expect("write");
        let wider = commit_all(&repo, "new unowned path");

        let unadopted_root = TempDir::new("adopt-dirty-none");
        let unadopted = verify_daemon(&unadopted_root.0, &repo, None).await;
        verify(&unadopted, &base, &head).await;
        let outcome = run_one(&unadopted, &config(&unadopted_root.0), StopAt::Settled)
            .await
            .expect("run")
            .expect("claimed");
        assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:notes.txt"));
        unadopted.shutdown();

        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        adopt(&daemon, "agent-adopter", &base, &["./notes.txt"]).await;
        verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .expect("claimed");
        assert!(
            outcome.passed,
            "preexisting dirty path is exempt: {outcome:?}"
        );

        verify(&daemon, &base, &wider).await;
        let outcome = run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .expect("claimed");
        assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:c.txt"));
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_reassignment_or_readoption_after_verify_stales_the_attempt() {
        let root = TempDir::new("adopt-stale");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        adopt(&daemon, "agent-adopter", &base, &[]).await;

        let reassigned = verify(&daemon, &base, &head).await;
        daemon
            .host(|tx| {
                let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
                node.owner = "agent-other".into();
                tx.put(node);
                Ok(())
            })
            .await
            .expect("host")
            .expect("reassign");
        let settled = daemon
            .host(move |tx| settle_attempt(tx, LANE, &reassigned, true))
            .await
            .expect("host");
        assert_eq!(
            settled.expect_err("reassigned").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        assert!(
            run_one(&daemon, &config, StopAt::Settled)
                .await
                .expect("run")
                .is_none(),
            "claim retires the stale intent"
        );

        adopt(&daemon, "agent-adopter", &base, &[]).await;
        let readopted = verify(&daemon, &base, &head).await;
        adopt(&daemon, "agent-adopter", &head, &[]).await;
        let settled = daemon
            .host(move |tx| settle_attempt(tx, LANE, &readopted, true))
            .await
            .expect("host");
        assert_eq!(
            settled.expect_err("re-adopted").code(),
            Some(v1::IssueCode::StaleTurn)
        );
        daemon.shutdown();
    }

    fn owe(tx: &mut Tx, base: &str) -> Result<(), Rejection> {
        use crate::plan_engine::pipelining::{ReconcileState, SpeculativeDep, Upstream, store};
        let dep = SpeculativeDep {
            base_sha: base.to_owned(),
            consumed_contracts: Default::default(),
            final_sha: None,
            proof: None,
            bump: None,
            state: ReconcileState::None,
        };
        store::put_upstream(tx, LANE, "upstream", Upstream::Speculative(dep))
    }

    async fn store_baseline(daemon: &AkortDaemon, sha: &str, conflicts: &[&str]) {
        let baseline = crate::plan_engine::pipelining::ReconcileBaseline {
            sha: sha.to_owned(),
            conflicts: conflicts.iter().map(|path| (*path).to_owned()).collect(),
        };
        daemon
            .host(move |tx| crate::plan_engine::pipelining::store::put_baseline(tx, LANE, baseline))
            .await
            .expect("host")
            .expect("baseline");
    }

    #[tokio::test]
    async fn a_reconciled_baseline_replaces_the_adopted_one_and_stales_the_attempt_in_flight() {
        let root = TempDir::new("reconciled-baseline");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        adopt(&daemon, "agent-adopter", &base, &[]).await;
        let in_flight = verify(&daemon, &base, &head).await;
        store_baseline(&daemon, &head, &[]).await;
        let settled = daemon
            .host(move |tx| settle_attempt(tx, LANE, &in_flight, true))
            .await
            .expect("host");
        assert_eq!(
            settled
                .expect_err("verified against the old baseline")
                .code(),
            Some(v1::IssueCode::StaleTurn)
        );
        let stale = verify_request(&daemon, &base, &head);
        let refused = daemon
            .host(move |tx| plan_verify_lane(tx, &stale).map(drop))
            .await
            .expect("host");
        assert_eq!(
            refused
                .expect_err("the adopted sha is no longer enforced")
                .code(),
            Some(v1::IssueCode::InvalidArgument)
        );
        verify(&daemon, &head, &head).await;
        daemon.shutdown();
    }

    #[tokio::test]
    async fn an_omitted_baseline_defaults_only_for_a_lane_with_deps() {
        let root = TempDir::new("default-baseline");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let omitted = v1::PlanVerifyLaneRequest {
            baseline_ref: None,
            ..verify_request(&daemon, &base, &head)
        };
        let request = omitted.clone();
        let refused = daemon
            .host(move |tx| plan_verify_lane(tx, &request).map(drop))
            .await
            .expect("host");
        assert_eq!(
            refused.expect_err("no deps, no default").code(),
            Some(v1::IssueCode::InvalidArgument)
        );
        let c1 = base.clone();
        let request = omitted.clone();
        daemon
            .host(move |tx| {
                owe(tx, &c1)?;
                plan_verify_lane(tx, &request).map(drop)
            })
            .await
            .expect("host")
            .expect("C1 of the single dep");
        assert_eq!(attestation(&daemon).baseline_id, base);

        store_baseline(&daemon, &head, &[]).await;
        daemon
            .host(move |tx| plan_verify_lane(tx, &omitted).map(drop))
            .await
            .expect("host")
            .expect("stored baseline");
        assert_eq!(attestation(&daemon).baseline_id, head);
        verify(&daemon, &base, &head).await;
        assert_eq!(
            attestation(&daemon).baseline_id,
            base,
            "a lane that was not adopted may still name its own baseline"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_baseline_conflict_path_needs_a_held_grant_not_a_dirty_exemption() {
        let root = TempDir::new("conflict-ownership");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let config = config(&root.0);
        adopt(&daemon, "agent-adopter", &base, &["logo.png"]).await;
        store_baseline(&daemon, &base, &["a.txt", "logo.png"]).await;
        verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .expect("claimed");
        assert!(!outcome.passed);
        assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:logo.png"));

        daemon
            .host(|tx| {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:logo.png"), 1)),
                    repo_id: REPO_ID.into(),
                    canonical_path: "logo.png".into(),
                    holder_lane_id: LANE.into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("grant");
        verify(&daemon, &base, &head).await;
        let outcome = run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .expect("claimed");
        assert!(outcome.passed, "every conflict path is held: {outcome:?}");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn only_a_passing_settlement_asks_the_reconciler_for_a_proof() {
        let root = TempDir::new("attested-hook");
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        let c1 = base.clone();
        daemon
            .host(move |tx| owe(tx, &c1))
            .await
            .expect("host")
            .expect("dep");
        for (passed, intents) in [(false, 0_i64), (true, 1)] {
            let attempt = verify(&daemon, &base, &head).await;
            daemon
                .host(move |tx| settle_attempt(tx, LANE, &attempt, passed))
                .await
                .expect("host")
                .expect("settle");
            let queued: i64 = daemon
                .store
                .read_sql(|sql| {
                    Ok(sql.query_row(
                        "SELECT count(*) FROM outbox WHERE kind = 'plan_reconcile'",
                        [],
                        |row| row.get(0),
                    )?)
                })
                .await
                .expect("count");
            assert_eq!(queued, intents);
        }
        daemon.shutdown();
    }
}
