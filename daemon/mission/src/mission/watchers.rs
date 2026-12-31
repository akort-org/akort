//! Watcher cursors, due-run claims and parent notification (D-12 runner on the maintenance tick).

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use sha2::Digest;

use super::agent_state::{refresh_mission, set_agent_state};
use super::completion;
use super::threads::non_empty;
use super::waves::{enqueue_system_wake, inbox_holds, withdraw_system_wake};
use super::{bump, mission_of_agent, watchers};
use crate::authz::CanonicalRole;
use crate::clock::ts;
use crate::error::{Rejection, issue, not_found};
use crate::ledger::{enum_field, revision, target};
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

/// Whether the agent only runs a watcher; read from its role, which outlives the `Watcher` row a removal deletes.
pub(super) fn is_watcher_agent(state: &DaemonState, agent_id: &str) -> bool {
    state
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| CanonicalRole::parse(&agent.role_key) == Some(CanonicalRole::Watcher))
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
#[doc(hidden)]
pub fn insert_cursor(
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

#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct DueCursor {
    #[doc(hidden)]
    pub watcher_id: String,
    #[doc(hidden)]
    pub spec: String,
    #[doc(hidden)]
    pub policy: String,
    #[doc(hidden)]
    pub generation: u64,
    #[doc(hidden)]
    pub last_fingerprint: Option<String>,
    #[doc(hidden)]
    pub next_run_ms: Option<i64>,
    #[doc(hidden)]
    pub consecutive_quiet: i64,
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
#[doc(hidden)]
pub fn fingerprint(state: &DaemonState, watcher_id: &str, spec: &str) -> Option<String> {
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

/// An open run's wake key; a `woken` run must have stored that key in `outcome`, a `claimed` one has no outcome yet.
fn claim_wake_key(run_id: &str, state: &str, outcome: Option<&str>) -> Result<String, Rejection> {
    let key = run_intent_key(run_id);
    let stored = (state == "woken").then_some(key.as_str());
    if outcome != stored {
        tracing::error!(%run_id, %state, ?outcome, "watcher run does not hold its wake key");
        return Err(issue(IssueCode::Unsupported));
    }
    Ok(key)
}

#[doc(hidden)]
pub fn expire_stranded(tx: &mut Tx, now: DateTime<Utc>) -> Result<(), Rejection> {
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
        let key = claim_wake_key(&run_id, &state, outcome.as_deref())?;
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
    let rows: Vec<(String, i64, String, Option<String>)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT run_id, watcher_generation, state, outcome FROM watcher_runs
                 WHERE watcher_id = ?1 AND watcher_generation < ?2 AND state IN ('claimed', 'woken')",
            )
            .map_err(sql_err)?;
        stmt.query_map(params![watcher_id, generation as i64], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_err)?
    };
    let root = watcher_root(tx, watcher_id);
    let now = tx.now;
    for (run_id, run_generation, state, outcome) in rows {
        let key = claim_wake_key(&run_id, &state, outcome.as_deref())?;
        expire_run(tx, &run_id, watcher_id, run_generation, &root, &key, now)?;
    }
    Ok(())
}

/// One due trigger: CAS-advances the cursor from the caller's snapshot, claims the run, then marks it quiet or wakes the watcher.
#[doc(hidden)]
pub fn run_trigger(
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

#[doc(hidden)]
pub fn set_watcher(tx: &mut Tx, request: &v1::SetWatcherRequest) -> Decision {
    let action: v1::WatcherAction = enum_field("action", request.action)?;
    let entity = non_empty(&target(&request.meta)?.entity_id).map(str::to_owned);
    let rule = request
        .rule_ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty());
    let watcher_id = entity
        .as_deref()
        .and_then(|id| {
            if tx.get::<v1::Watcher>(id).is_some() {
                Some(id.to_owned())
            } else {
                tx.rows::<v1::Watcher>()
                    .iter()
                    .find(|(_, watcher)| watcher.root_id == id)
                    .map(|(wid, _)| wid.clone())
            }
        })
        .or_else(|| {
            rule.and_then(|rid| {
                tx.rows::<v1::Watcher>()
                    .iter()
                    .find(|(_, watcher)| ref_id(&watcher.rule_ref) == rid)
                    .map(|(wid, _)| wid.clone())
            })
        })
        .ok_or_else(not_found)?;
    let mut watcher = tx
        .get::<v1::Watcher>(&watcher_id)
        .cloned()
        .ok_or_else(not_found)?;
    let rule_id = ref_id(&watcher.rule_ref);
    let agent_id = watcher.root_id.clone();
    let (rev, result) = if action == v1::WatcherAction::Remove {
        tx.remove::<v1::Watcher>(&watcher_id);
        if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id).filter(|m| !m.is_empty())
        {
            let internal = tx.internal();
            internal
                .removed_watcher_missions
                .insert(watcher_id.clone(), mission_id);
            internal.removed_watcher_targets.insert(
                watcher_id.clone(),
                crate::state::RemovedWatcherTarget {
                    root_id: agent_id.clone(),
                    rule_id: rule_id.clone(),
                    generation: 0,
                    mission_id: String::new(),
                },
            );
        }
        let rev = revision(&watcher.r#ref) + 1;
        tx.emit(v1::event::Change::Invalidated(tx.make_ref(
            "watchers",
            &watcher_id,
            rev,
        )));
        (rev, watcher.r#ref)
    } else {
        let internal = tx.internal();
        internal.removed_watcher_missions.remove(&watcher_id);
        internal.removed_watcher_targets.remove(&watcher_id);
        watcher.enabled = action == v1::WatcherAction::Enable;
        let rev = bump(&mut watcher.r#ref);
        let result = watcher.r#ref.clone();
        tx.put(watcher);
        (rev, result)
    };
    watchers::on_set_watcher(tx, &watcher_id, action)?;
    match action {
        v1::WatcherAction::Enable => set_agent_state(tx, &agent_id, AgentState::Waiting)?,
        v1::WatcherAction::Disable | v1::WatcherAction::Remove => {
            completion::finish(tx, &agent_id, AgentState::Stopped, None)?
        }
    };
    if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(Accepted::completed(rev, result))
}

#[cfg(test)]
mod ending_tests;

#[cfg(test)]
mod tests {
    use super::*;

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
