//! Watcher cursors, due-run claims and parent notification (D-12 runner on the maintenance tick).

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use sha2::Digest;
use tonic::Status;

use super::waves::{enqueue_system_wake, inbox_holds, withdraw_system_wake};
use super::{bump, mission_of_agent};
use crate::clock::ts;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue, not_found};
use crate::state::{DaemonState, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

const DEFAULT_INTERVAL_MS: i64 = 30 * 60 * 1000;
const WATCHER_TIMEOUT_MS: i64 = 30 * 60 * 1000;
const MAX_QUIET_BACKOFF_SHIFT: i64 = 3;

const RUN_WAKE_PREFIX: &str = "watcher_run:";

/// The watcher-agent wake for one run; recovery derives the same key from `run_id`.
pub fn run_intent_key(run_id: &str) -> String {
    format!("{RUN_WAKE_PREFIX}{run_id}")
}

/// The parent wake for one notified run.
pub fn notify_intent_key(run_id: &str) -> String {
    format!("watcher_notify:{run_id}")
}

fn sql_err(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

/// Drain-time fence: a run wake is delivered only while its run is woken at the watcher's current generation.
pub(crate) fn wake_is_current(tx: &Tx, wake_key: &str) -> Result<bool, Rejection> {
    let Some(run_id) = wake_key.strip_prefix(RUN_WAKE_PREFIX) else {
        return Ok(true);
    };
    let run: Option<(String, i64, String)> = tx
        .sql
        .query_row(
            "SELECT watcher_id, watcher_generation, state FROM watcher_runs WHERE run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql_err)?;
    let Some((watcher_id, generation, state)) = run else {
        return Ok(false);
    };
    Ok(state == "woken" && cursor_generation(tx, &watcher_id)? == Some(generation as u64))
}

fn cursor_generation(tx: &Tx, watcher_id: &str) -> Result<Option<u64>, Rejection> {
    tx.sql
        .query_row(
            "SELECT generation FROM watcher_cursors WHERE watcher_id = ?1",
            [watcher_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map(|g| g.map(|g| g as u64))
        .map_err(sql_err)
}

/// `NotifyWatcherParent`: `woken` → `notified`; tombstoned or stale generations are `STALE_TURN`.
pub fn notify_watcher_parent(tx: &mut Tx, request: &v1::NotifyWatcherParentRequest) -> Decision {
    let watcher_id = request.watcher_id.as_str();
    let (root_id, live) = match tx.get::<v1::Watcher>(watcher_id) {
        Some(watcher) => (watcher.root_id.clone(), true),
        None => match tx.internal_ref().removed_watcher_targets.get(watcher_id) {
            Some(tomb) => (tomb.root_id.clone(), false),
            None => return Err(not_found()),
        },
    };
    if tx.actor != root_id {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if !live || cursor_generation(tx, watcher_id)? != Some(request.watcher_generation) {
        return Err(issue(IssueCode::StaleTurn));
    }
    let run: Option<(String, String, Option<String>)> = tx
        .sql
        .query_row(
            "SELECT run_id, state, notification_idempotency_key FROM watcher_runs
             WHERE watcher_id = ?1 AND watcher_generation = ?2 AND trigger_key = ?3",
            params![
                watcher_id,
                request.watcher_generation as i64,
                request.trigger_key
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql_err)?;
    let Some((run_id, state, key)) = run else {
        return Err(not_found());
    };
    match state.as_str() {
        "notified" if key.as_deref() == Some(request.notification_idempotency_key.as_str()) => {
            let run_ref = tx
                .get::<v1::WatcherRun>(&run_id)
                .and_then(|run| run.r#ref.clone());
            return Ok(Accepted::completed(request.watcher_generation, run_ref));
        }
        "notified" => return Err(issue(IssueCode::IdempotencyConflict)),
        "woken" => {}
        _ => return Err(issue(IssueCode::StaleTurn)),
    }
    tx.sql
        .execute(
            "UPDATE watcher_runs SET state = 'notified', outcome = 'notified',
               notification_idempotency_key = ?2, finished_at = ?3 WHERE run_id = ?1",
            params![
                run_id,
                request.notification_idempotency_key,
                tx.now.to_rfc3339()
            ],
        )
        .map_err(sql_err)?;
    let parent = tx
        .get::<v1::Agent>(&root_id)
        .and_then(|agent| agent.parent_id.clone())
        .filter(|id| !id.is_empty());
    if let Some(parent) = parent {
        let text = format!(
            "Watcher {watcher_id} reports on trigger {}.{}",
            request.trigger_key,
            request
                .result_ref
                .as_ref()
                .map(|r| format!(" Result: {} {}.", r.kind, r.id))
                .unwrap_or_default()
        );
        enqueue_system_wake(
            tx,
            &parent,
            &notify_intent_key(&run_id),
            text,
            request.result_ref.clone(),
        )?;
    }
    let run_ref = settle_run_row(
        tx,
        &run_id,
        v1::WatcherRunOutcome::Notified,
        request.result_ref.clone(),
    );
    Ok(Accepted::completed(request.watcher_generation, run_ref))
}

/// Updates the `WatcherRun` read projection; returns its ref.
fn settle_run_row(
    tx: &mut Tx,
    run_id: &str,
    outcome: v1::WatcherRunOutcome,
    result_ref: Option<v1::Ref>,
) -> Option<v1::Ref> {
    let mut run = tx.get::<v1::WatcherRun>(run_id).cloned()?;
    run.outcome = Some(outcome as i32);
    if outcome != v1::WatcherRunOutcome::Running {
        run.finished_at = Some(ts(tx.now));
    }
    if result_ref.is_some() {
        run.result_ref = result_ref;
    }
    bump(&mut run.r#ref);
    let r = run.r#ref.clone();
    tx.put(run);
    r
}

/// `set_watcher` hook: ENABLE upserts the cursor; DISABLE/REMOVE bump its generation.
pub fn on_set_watcher(
    tx: &mut Tx,
    watcher_id: &str,
    action: v1::WatcherAction,
) -> Result<(), Rejection> {
    let (rule_id, generation) = tx
        .get::<v1::Watcher>(watcher_id)
        .map(|w| (ref_id(&w.rule_ref), w.generation))
        .or_else(|| {
            tx.internal_ref()
                .removed_watcher_targets
                .get(watcher_id)
                .map(|t| (t.rule_id.clone(), t.generation))
        })
        .unwrap_or_default();
    insert_cursor(tx, watcher_id, &rule_id, generation)?;
    if action == v1::WatcherAction::Enable {
        tx.sql
            .execute(
                "UPDATE watcher_cursors SET next_run_ms = NULL, consecutive_quiet = 0 WHERE watcher_id = ?1",
                [watcher_id],
            )
            .map_err(sql_err)?;
    } else {
        tx.sql
            .execute(
                "UPDATE watcher_cursors SET generation = generation + 1 WHERE watcher_id = ?1",
                [watcher_id],
            )
            .map_err(sql_err)?;
    }
    let generation = cursor_generation(tx, watcher_id)?.unwrap_or(1);
    if action != v1::WatcherAction::Enable {
        expire_superseded_runs(tx, watcher_id, generation)?;
    }
    if action == v1::WatcherAction::Remove {
        let internal = tx.internal();
        let mission_id = internal
            .removed_watcher_missions
            .get(watcher_id)
            .cloned()
            .unwrap_or_default();
        if let Some(tomb) = internal.removed_watcher_targets.get_mut(watcher_id) {
            tomb.generation = generation;
            tomb.mission_id = mission_id;
        }
    } else if let Some(mut watcher) = tx.get::<v1::Watcher>(watcher_id).cloned()
        && watcher.generation != generation
    {
        watcher.generation = generation;
        tx.put(watcher);
    }
    Ok(())
}

/// Creates a watcher's cursor at `generation` (at least 1) unless one exists.
fn insert_cursor(
    tx: &Tx,
    watcher_id: &str,
    rule_id: &str,
    generation: u64,
) -> Result<(), Rejection> {
    let spec = serde_json::json!({ "rule_id": rule_id, "interval_ms": DEFAULT_INTERVAL_MS });
    tx.sql
        .execute(
            "INSERT INTO watcher_cursors (watcher_id, trigger_spec_json, generation) VALUES (?1, ?2, ?3)
             ON CONFLICT (watcher_id) DO NOTHING",
            params![watcher_id, spec.to_string(), generation.max(1) as i64],
        )
        .map_err(sql_err)?;
    Ok(())
}

/// Cursors for watchers enabled before 0005 cursors existed, so `run_due` sees every enabled watcher.
async fn bootstrap_cursors(daemon: &AkortDaemon) -> Result<(), Status> {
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

#[derive(Debug, Clone)]
pub(crate) struct DueCursor {
    watcher_id: String,
    spec: String,
    policy: String,
    generation: u64,
    last_fingerprint: Option<String>,
    next_run_ms: Option<i64>,
    consecutive_quiet: i64,
}

/// The slot a due cursor runs now (if any) and its next due time, per catch-up policy.
fn plan_trigger(
    next_run_ms: Option<i64>,
    interval_ms: i64,
    consecutive_quiet: i64,
    policy: &str,
    now_ms: i64,
) -> (Option<i64>, i64) {
    let step = interval_ms.max(1) << consecutive_quiet.clamp(0, MAX_QUIET_BACKOFF_SHIFT);
    let Some(due) = next_run_ms else {
        return (Some(now_ms), now_ms + step);
    };
    let missed = (now_ms - due) / interval_ms.max(1);
    match policy {
        "skip" if missed > 0 => (None, due + (missed + 1) * interval_ms.max(1)),
        "run_once" => (Some(due), due + interval_ms.max(1)),
        _ => {
            let slot = due + missed * interval_ms.max(1);
            (Some(slot), slot + step)
        }
    }
}

/// Activity fingerprint of the watcher's mission: plan nodes and their findings, never agents.
fn fingerprint(state: &DaemonState, watcher_id: &str, spec: &str) -> Option<String> {
    let watcher = state.get::<v1::Watcher>(watcher_id).filter(|w| w.enabled)?;
    let mission_id = mission_of_agent(state, &watcher.root_id)?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(spec.as_bytes());
    for (node_id, meta) in &state.internal.nodes {
        if meta.mission_id != mission_id {
            continue;
        }
        if let Some(node) = state.get::<v1::PlanNode>(node_id) {
            hasher.update(format!("n:{node_id}:{};", node.revision).as_bytes());
        }
    }
    for (id, finding) in state.rows::<v1::Finding>() {
        let in_mission = state
            .internal
            .nodes
            .get(&finding.lane_id)
            .is_some_and(|meta| meta.mission_id == mission_id);
        if in_mission {
            let rev = finding.r#ref.as_ref().map_or(0, |r| r.revision);
            hasher.update(format!("f:{id}:{rev};").as_bytes());
        }
    }
    Some(hex::encode(hasher.finalize()))
}

fn interval_of(spec: &str) -> i64 {
    serde_json::from_str::<serde_json::Value>(spec)
        .ok()
        .and_then(|v| v.get("interval_ms").and_then(serde_json::Value::as_i64))
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_INTERVAL_MS)
}

/// Expires `woken` runs whose wake settled or whose agent stopped without a notify.
pub async fn recover_stranded(daemon: &AkortDaemon, now: DateTime<Utc>) -> Result<(), Status> {
    let recovered = daemon.host(move |tx| expire_stranded(tx, now)).await?;
    recovered.map_err(crate::error::issue_status)
}

/// The wake key persisted on a `woken` claim; runs claimed before it was stored fall back to the derived key.
fn claim_wake_key(run_id: &str, outcome: Option<&str>) -> String {
    match outcome {
        Some(key) if key != "woken" && !key.is_empty() => key.to_owned(),
        _ => run_intent_key(run_id),
    }
}

fn expire_stranded(tx: &mut Tx, now: DateTime<Utc>) -> Result<(), Rejection> {
    type Row = (String, String, i64, String, String, Option<String>);
    let rows: Vec<Row> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT run_id, watcher_id, watcher_generation, state, started_at, outcome FROM watcher_runs
                 WHERE state IN ('claimed', 'woken')",
            )
            .map_err(sql_err)?;
        stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_err)?
    };
    let now_ms = now.timestamp_millis();
    for (run_id, watcher_id, generation, state, started_at, outcome) in rows {
        let key = claim_wake_key(&run_id, outcome.as_deref());
        let root = watcher_root(tx, &watcher_id);
        if state == "woken" {
            let started_ms =
                DateTime::parse_from_rfc3339(&started_at).map_or(0, |t| t.timestamp_millis());
            if now_ms - started_ms < WATCHER_TIMEOUT_MS {
                continue;
            }
            // The wake left the inbox with a started turn.
            let effect_over = !inbox_holds(tx, &root, &key);
            let agent_gone = tx.get::<v1::Agent>(&root).is_none_or(|agent| {
                matches!(
                    agent_state(agent),
                    Some(AgentState::Stopped | AgentState::Failed)
                )
            });
            if !effect_over && !agent_gone {
                continue;
            }
        }
        expire_run(tx, &run_id, &watcher_id, generation, &root, &key, now)?;
    }
    Ok(())
}

fn watcher_root(tx: &Tx, watcher_id: &str) -> String {
    tx.get::<v1::Watcher>(watcher_id)
        .map(|w| w.root_id.clone())
        .or_else(|| {
            tx.internal_ref()
                .removed_watcher_targets
                .get(watcher_id)
                .map(|t| t.root_id.clone())
        })
        .unwrap_or_default()
}

/// Expires one open run: withdraws its undelivered wake, re-arms its cursor if still current, fails the projection.
fn expire_run(
    tx: &mut Tx,
    run_id: &str,
    watcher_id: &str,
    generation: i64,
    root: &str,
    wake_key: &str,
    now: DateTime<Utc>,
) -> Result<(), Rejection> {
    withdraw_system_wake(tx, root, wake_key);
    tx.sql
        .execute(
            "UPDATE watcher_runs SET state = 'expired', outcome = 'expired', finished_at = ?2
             WHERE run_id = ?1",
            params![run_id, now.to_rfc3339()],
        )
        .map_err(sql_err)?;
    tx.sql
        .execute(
            "UPDATE watcher_cursors SET last_fingerprint = NULL,
               next_run_ms = CASE catchup_policy WHEN 'skip' THEN ?3 + json_extract(trigger_spec_json, '$.interval_ms') ELSE ?3 END
             WHERE watcher_id = ?1 AND generation = ?2",
            params![watcher_id, generation, now.timestamp_millis()],
        )
        .map_err(sql_err)?;
    settle_run_row(tx, run_id, v1::WatcherRunOutcome::Failed, None);
    Ok(())
}

/// Disable/remove fence: every open run of an older generation expires, so its wake is never delivered.
fn expire_superseded_runs(tx: &mut Tx, watcher_id: &str, generation: u64) -> Result<(), Rejection> {
    let rows: Vec<(String, i64, Option<String>)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT run_id, watcher_generation, outcome FROM watcher_runs
                 WHERE watcher_id = ?1 AND watcher_generation < ?2 AND state IN ('claimed', 'woken')",
            )
            .map_err(sql_err)?;
        stmt.query_map(params![watcher_id, generation as i64], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_err)?
    };
    let root = watcher_root(tx, watcher_id);
    let now = tx.now;
    for (run_id, run_generation, outcome) in rows {
        let key = claim_wake_key(&run_id, outcome.as_deref());
        expire_run(tx, &run_id, watcher_id, run_generation, &root, &key, now)?;
    }
    Ok(())
}

async fn due_cursors(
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

/// One due trigger: CAS-advances the cursor from the caller's snapshot, claims the run, then marks it quiet or wakes the watcher.
pub(crate) fn run_trigger(
    tx: &mut Tx,
    cursor: &DueCursor,
    fingerprint: &str,
    now: DateTime<Utc>,
) -> Result<(), Rejection> {
    let watcher_id = cursor.watcher_id.as_str();
    let watcher = tx
        .get::<v1::Watcher>(watcher_id)
        .filter(|w| w.enabled)
        .cloned()
        .ok_or_else(|| issue(IssueCode::StaleTurn))?;
    if cursor_generation(tx, watcher_id)? != Some(cursor.generation) {
        return Err(issue(IssueCode::StaleTurn));
    }
    let now_ms = now.timestamp_millis();
    let (slot, next_run_ms) = plan_trigger(
        cursor.next_run_ms,
        interval_of(&cursor.spec),
        cursor.consecutive_quiet,
        &cursor.policy,
        now_ms,
    );
    let advanced = tx
        .sql
        .execute(
            "UPDATE watcher_cursors SET next_run_ms = ?2
             WHERE watcher_id = ?1 AND generation = ?3 AND next_run_ms IS ?4
               AND consecutive_quiet = ?5 AND last_fingerprint IS ?6",
            params![
                watcher_id,
                next_run_ms,
                cursor.generation as i64,
                cursor.next_run_ms,
                cursor.consecutive_quiet,
                cursor.last_fingerprint
            ],
        )
        .map_err(sql_err)?;
    if advanced == 0 {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let Some(slot) = slot else {
        return Ok(());
    };
    let trigger_key = format!("slot:{slot}");
    let run_id = uuid::Uuid::now_v7().to_string();
    let claimed = tx
        .sql
        .execute(
            "INSERT INTO watcher_runs (run_id, watcher_id, watcher_generation, trigger_key, state, started_at)
             VALUES (?1, ?2, ?3, ?4, 'claimed', ?5)
             ON CONFLICT (watcher_id, watcher_generation, trigger_key) DO NOTHING",
            params![
                run_id,
                watcher_id,
                cursor.generation as i64,
                trigger_key,
                now.to_rfc3339()
            ],
        )
        .map_err(sql_err)?;
    if claimed == 0 {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let quiet = cursor.last_fingerprint.as_deref() == Some(fingerprint);
    if quiet {
        tx.sql
            .execute(
                "UPDATE watcher_cursors SET consecutive_quiet = consecutive_quiet + 1 WHERE watcher_id = ?1",
                [watcher_id],
            )
            .map_err(sql_err)?;
        tx.sql
            .execute(
                "UPDATE watcher_runs SET state = 'quiet', outcome = 'quiet', finished_at = ?2 WHERE run_id = ?1",
                params![run_id, now.to_rfc3339()],
            )
            .map_err(sql_err)?;
    } else {
        let text = format!(
            "Watcher {watcher_id} trigger {trigger_key} (generation {}): state changed; check and notify your parent if needed.",
            cursor.generation
        );
        let wake_key = run_intent_key(&run_id);
        enqueue_system_wake(tx, &watcher.root_id, &wake_key, text, None)?;
        tx.sql
            .execute(
                "UPDATE watcher_cursors SET consecutive_quiet = 0, last_fingerprint = ?2 WHERE watcher_id = ?1",
                params![watcher_id, fingerprint],
            )
            .map_err(sql_err)?;
        // A woken claim keeps its wake's intent key in `outcome` until it is notified or expired.
        tx.sql
            .execute(
                "UPDATE watcher_runs SET state = 'woken', outcome = ?2 WHERE run_id = ?1",
                params![run_id, wake_key],
            )
            .map_err(sql_err)?;
    }
    let run_outcome = if quiet {
        v1::WatcherRunOutcome::Quiet
    } else {
        v1::WatcherRunOutcome::Running
    };
    tx.put(v1::WatcherRun {
        r#ref: Some(tx.make_ref("watcher_runs", &run_id, 1)),
        watcher_id: watcher_id.to_owned(),
        started_at: Some(ts(now)),
        finished_at: quiet.then(|| ts(now)),
        outcome: Some(run_outcome as i32),
        result_ref: None,
        watcher_generation: cursor.generation,
        trigger_key,
    });
    let mut watcher = watcher;
    watcher.last_run_at = Some(ts(now));
    tx.put(watcher);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};

    fn seeded(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        (daemon, dir)
    }

    /// The fixture watcher's cursor snapshot and fingerprint, as `run_due` reads them outside the writer.
    async fn snapshot(daemon: &AkortDaemon) -> (DueCursor, String) {
        bootstrap_cursors(daemon).await.expect("bootstrap");
        let cursor = due_cursors(
            daemon,
            at(11, 0).timestamp_millis(),
            Some(ids::WATCHER_PRS.into()),
        )
        .await
        .expect("due")
        .pop()
        .expect("fixture watcher due");
        let fp = daemon
            .read(|s| fingerprint(s, ids::WATCHER_PRS, &cursor.spec))
            .expect("fingerprint");
        (cursor, fp)
    }

    async fn count(daemon: &AkortDaemon, sql: &'static str) -> i64 {
        daemon
            .query_ledger(move |conn| Ok(conn.query_row(sql, [], |row| row.get(0))?))
            .await
            .expect("count")
    }

    const RUNS: &str = "SELECT COUNT(*) FROM watcher_runs WHERE watcher_id = 'watcher-prs'";
    const WAKES: &str =
        "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = 'agent-pr-watch'";

    #[tokio::test]
    async fn a_stale_cursor_snapshot_loses_the_claim_cas() {
        let (daemon, dir) = seeded("watch-cas");
        let (cursor, fp) = snapshot(&daemon).await;
        let now = at(11, 0);
        let (first, second) = (cursor.clone(), fp.clone());
        daemon
            .host(move |tx| run_trigger(tx, &first, &second, now))
            .await
            .expect("host")
            .expect("first claim");
        let lost = daemon
            .host(move |tx| run_trigger(tx, &cursor, &fp, now + chrono::Duration::seconds(1)))
            .await
            .expect("host")
            .expect_err("same-generation snapshot is stale");
        assert_eq!(lost.code(), Some(IssueCode::RevisionConflict));
        assert_eq!(
            (count(&daemon, RUNS).await, count(&daemon, WAKES).await),
            (1, 1)
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_claim_and_its_wake_roll_back_together() {
        let (daemon, dir) = seeded("watch-rollback");
        let (cursor, fp) = snapshot(&daemon).await;
        let crashed = daemon
            .host(move |tx| {
                run_trigger(tx, &cursor, &fp, at(11, 0))?;
                Err::<(), _>(issue(IssueCode::Unsupported))
            })
            .await
            .expect("host");
        assert!(crashed.is_err());
        assert_eq!(
            (count(&daemon, RUNS).await, count(&daemon, WAKES).await),
            (0, 0)
        );
        assert_eq!(
            count(
                &daemon,
                "SELECT COUNT(*) FROM watcher_cursors WHERE watcher_id = 'watcher-prs' AND next_run_ms IS NULL"
            )
            .await,
            1
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    const H: i64 = 3_600_000;

    #[test]
    fn catchup_policies_pick_slots() {
        assert_eq!(
            plan_trigger(None, H, 0, "coalesce_one", 10),
            (Some(10), 10 + H)
        );
        assert_eq!(
            plan_trigger(Some(0), H, 0, "coalesce_one", 3 * H + 5),
            (Some(3 * H), 4 * H)
        );
        assert_eq!(
            plan_trigger(Some(0), H, 0, "run_once", 3 * H + 5),
            (Some(0), H)
        );
        assert_eq!(
            plan_trigger(Some(0), H, 0, "skip", 3 * H + 5),
            (None, 4 * H)
        );
        assert_eq!(plan_trigger(Some(0), H, 0, "skip", 5), (Some(0), H));
        assert_eq!(
            plan_trigger(Some(0), H, 2, "coalesce_one", 5),
            (Some(0), 4 * H)
        );
    }
}
