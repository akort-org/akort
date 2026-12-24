use akort_proto::v1;
use akort_proto::v1::IssueCode;
use chrono::{DateTime, Utc};
use rusqlite::params;
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::mission::watchers::{
    DueCursor, expire_stranded, fingerprint, insert_cursor, run_trigger,
};
use crate::mission::waves::wake_if_idle;
use crate::state::ref_id;

/// Cursors for watchers enabled before 0005 cursors existed, so `run_due` sees every enabled watcher.
pub(crate) async fn bootstrap_cursors(daemon: &AkortDaemon) -> Result<(), Status> {
    let enabled: Vec<(String, String, u64)> = daemon.read(|s| {
        s.rows::<v1::Watcher>()
            .iter()
            .filter(|(_, w)| w.enabled)
            .map(|(id, w)| (id.clone(), ref_id(&w.rule_ref), w.generation))
            .collect()
    });
    if enabled.is_empty() {
        return Ok(());
    }
    let known: std::collections::HashSet<String> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare("SELECT watcher_id FROM watcher_cursors")?;
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(ids)
        })
        .await?;
    let missing: Vec<_> = enabled
        .into_iter()
        .filter(|(id, _, _)| !known.contains(id))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    daemon
        .host(move |tx| {
            for (id, rule_id, generation) in &missing {
                insert_cursor(tx, id, rule_id, *generation)?;
            }
            Ok(())
        })
        .await?
        .map_err(crate::error::issue_status)
}

/// Expires `woken` runs whose wake settled or whose agent stopped without a notify.
pub async fn recover_stranded(daemon: &AkortDaemon, now: DateTime<Utc>) -> Result<(), Status> {
    let recovered = daemon.host(move |tx| expire_stranded(tx, now)).await?;
    recovered.map_err(crate::error::issue_status)
}

pub(crate) async fn due_cursors(
    daemon: &AkortDaemon,
    now_ms: i64,
    only: Option<String>,
) -> Result<Vec<DueCursor>, Status> {
    daemon
        .query_ledger(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT watcher_id, trigger_spec_json, catchup_policy, generation, last_fingerprint,
                        next_run_ms, consecutive_quiet
                 FROM watcher_cursors
                 WHERE (next_run_ms IS NULL OR next_run_ms <= ?1) AND (?2 IS NULL OR watcher_id = ?2)",
            )?;
            let rows = stmt
                .query_map(params![now_ms, only], |row| {
                    Ok(DueCursor {
                        watcher_id: row.get(0)?,
                        spec: row.get(1)?,
                        policy: row.get(2)?,
                        generation: row.get::<_, i64>(3)? as u64,
                        last_fingerprint: row.get(4)?,
                        next_run_ms: row.get(5)?,
                        consecutive_quiet: row.get(6)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
}

/// Claims due watcher runs and enqueues their wakes, one writer tx per trigger.
/// A lost cursor CAS is retried once from a fresh read; other rejections are logged and surfaced.
pub async fn run_due(daemon: &AkortDaemon, now: DateTime<Utc>) -> Result<(), Status> {
    bootstrap_cursors(daemon).await?;
    let now_ms = now.timestamp_millis();
    let mut rejected = 0usize;
    for first in due_cursors(daemon, now_ms, None).await? {
        let mut cursor = first;
        for attempt in 0..2 {
            let watcher_id = cursor.watcher_id.clone();
            let Some(fp) = daemon.read(|s| fingerprint(s, &watcher_id, &cursor.spec)) else {
                break;
            };
            let claim = cursor.clone();
            let outcome = daemon
                .host(move |tx| run_trigger(tx, &claim, &fp, now))
                .await?;
            let Err(rejection) = outcome else {
                break;
            };
            match rejection.code() {
                Some(IssueCode::RevisionConflict) if attempt == 0 => {
                    match due_cursors(daemon, now_ms, Some(watcher_id)).await?.pop() {
                        Some(fresh) => cursor = fresh,
                        None => break,
                    }
                }
                Some(IssueCode::RevisionConflict | IssueCode::StaleTurn) => {
                    tracing::debug!(%watcher_id, code = ?rejection.code(), "watcher trigger superseded");
                    break;
                }
                code => {
                    tracing::warn!(%watcher_id, ?code, "watcher trigger rejected");
                    rejected += 1;
                    break;
                }
            }
        }
    }
    if rejected > 0 {
        return Err(Status::internal(format!(
            "{rejected} watcher trigger(s) rejected"
        )));
    }
    Ok(())
}

/// Maintenance: re-arms a released wake whose backoff has elapsed; pushes, boundaries and resume re-arm sooner.
pub async fn rearm_released_wakes(
    daemon: &crate::daemon::AkortDaemon,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), tonic::Status> {
    let now_ms = now.timestamp_millis();
    let due: Vec<String> = daemon.read(|s| {
        s.internal
            .agents
            .iter()
            .filter(|(_, meta)| {
                !meta.system_inbox.is_empty()
                    && meta.wake_retry_at_ms.is_some_and(|at| at <= now_ms)
            })
            .map(|(id, _)| id.clone())
            .collect()
    });
    if due.is_empty() {
        return Ok(());
    }
    daemon
        .host(move |tx| {
            for agent_id in &due {
                wake_if_idle(tx, agent_id)?;
            }
            Ok(())
        })
        .await?
        .map_err(crate::error::issue_status)
}
