use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use akort_proto::v1;
use serde_json::json;

use super::git::TempHome;
use super::snapshot::{Snapshot, resolve_commit};
use super::spool::{Spool, journal_path, publish_manifest, write_durable};
use super::worker::{
    AttemptOutcome, AttemptSpec, BUDGET_EXCEEDED, DIFF_MEMORY_LIMIT_EXCEEDED, DIFF_UNAVAILABLE,
    EntryStatus, FAILED_ENTRIES, MAX_FAILED_ENTRIES, NOT_A_COMMIT, PathScope, REPO_UNBOUND,
    SNAPSHOT_MUTATED, SNAPSHOT_UNAVAILABLE, out_of_scope,
};
use super::{
    DiffCounts, DiffSink, ManifestRecord, RawEntry, VerifyAbort, VerifyCommand, VerifyConfig,
    entry_status, git,
};
use crate::state::FailedEntry;

/// Runs one attempt to a journaled, published manifest without touching the database; `Err` is manifest I/O only.
pub fn run_attempt(spec: &AttemptSpec, config: &VerifyConfig) -> io::Result<AttemptOutcome> {
    persist_attempt(spec, config, true, |snapshot_root, spool| {
        evaluate(spec, config, snapshot_root, spool)
    })
}

/// Spool → fsync → journal `attempt → digest` (fsync) → publish into `sha256/` (rename + dir fsync).
pub(super) fn persist_attempt(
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

pub(super) fn roots(config: &VerifyConfig) -> io::Result<(&Path, &Path)> {
    match (&config.snapshot_root, &config.manifest_root) {
        (Some(snapshot), Some(manifest)) => Ok((snapshot, manifest)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "verify roots unresolved",
        )),
    }
}

#[derive(Default)]
pub(super) struct Verdict {
    reason: Option<String>,
    counts: DiffCounts,
    failed_entries: Vec<FailedEntry>,
    failed_entries_total: u64,
}

impl Verdict {
    pub(super) fn failed(reason: impl Into<String>) -> Self {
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

pub(super) fn evaluate(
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
        let status = entry_status(&entry)?;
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
