use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rusqlite::params;
use tonic::Status;

use super::evaluate::roots;
use super::git::TempHome;
use super::snapshot::{git_ok, remove_worktree};
use super::spool::{journal_path, present, read_journal, record_recovery, spool_path};
use super::worker::{
    AttemptOutcome, ORPHAN_AGE_HOURS, RECOVERY, TRASH_DIR, in_flight, settle_outcome, sql_error,
};
use super::{
    MANIFEST_MEDIA_TYPE, VERIFY_KIND, VerifyConfig, attempt_of, attempt_row, intent_key, wake,
};
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue_status};
use crate::plan_engine::verify::worker;
use crate::storage::Tx;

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
    let repos: Vec<String> = crate::internal::read_sql(daemon, |sql| {
        let mut statement = sql.prepare("SELECT repo_root FROM project_repo_bindings")?;
        let roots = statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(roots)
    })
    .await?;
    let claimed: BTreeSet<String> = crate::internal::read_sql(daemon, |sql| {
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
pub(super) fn sweep_files(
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

pub(super) fn dir_entries(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect()
        })
        .unwrap_or_default()
}

/// Starts the `verify:*` outbox consumer; it exits on daemon shutdown.
pub fn spawn_verify_worker(
    daemon: Arc<AkortDaemon>,
    config: VerifyConfig,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(worker::run(daemon, config))
}

/// Boot/maintenance recovery: re-attach spooled manifests, drop stale orphans and snapshot worktrees.
pub async fn sweep_orphans(
    daemon: &AkortDaemon,
    config: &VerifyConfig,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), Status> {
    worker::recover(daemon, config, now).await
}
