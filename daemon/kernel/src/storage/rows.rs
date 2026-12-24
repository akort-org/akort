//! Scheduled-task and commit-DAG outcome rows.

use akort_proto::v1;
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};

use super::tx::Tx;
use crate::error::DaemonError;

pub fn upsert_scheduled_task_row(tx: &Tx<'_>, task: &v1::ScheduledTask) -> Result<(), DaemonError> {
    let body = task.encode_to_vec();
    tx.sql
        .prepare_cached(
            "INSERT INTO scheduled_tasks (
            id, project_id, bound_mission_id, title, enabled, next_run_at_ms,
            run_count, last_run_at_ms, last_run_status, updated_at_ms,
            created_at_ms, client_request_id, body
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(id) DO UPDATE SET
            project_id = excluded.project_id,
            bound_mission_id = excluded.bound_mission_id,
            title = excluded.title,
            enabled = excluded.enabled,
            next_run_at_ms = excluded.next_run_at_ms,
            run_count = excluded.run_count,
            last_run_at_ms = excluded.last_run_at_ms,
            last_run_status = excluded.last_run_status,
            updated_at_ms = excluded.updated_at_ms,
            created_at_ms = excluded.created_at_ms,
            client_request_id = excluded.client_request_id,
            body = excluded.body",
        )?
        .execute(params![
            task.id,
            task.project_id,
            task.bound_mission_id,
            task.title,
            i64::from(task.enabled),
            task.next_run_at_ms,
            i64::from(task.run_count),
            task.last_run_at_ms,
            task.last_run_status,
            task.updated_at_ms,
            task.created_at_ms,
            task.client_request_id,
            body,
        ])?;
    Ok(())
}

#[doc(hidden)]
pub fn read_commit_dag_outcome(
    conn: &Connection,
    actor: &str,
    env: &str,
    client_request_id: &str,
    device_id: &str,
) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT outcome_json FROM commit_dag_outcomes
         WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3 AND device_id = ?4",
        params![actor, env, client_request_id, device_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

#[doc(hidden)]
pub fn write_commit_dag_outcome(
    conn: &Connection,
    actor: &str,
    env: &str,
    client_request_id: &str,
    device_id: &str,
    outcome_json: &str,
) -> Result<(), DaemonError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO commit_dag_outcomes
         (actor, environment_id, client_request_id, device_id, outcome_json)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        actor,
        env,
        client_request_id,
        device_id,
        outcome_json
    ])?;
    Ok(())
}

pub fn delete_scheduled_task_row(tx: &Tx<'_>, id: &str) -> Result<(), DaemonError> {
    tx.sql
        .prepare_cached("DELETE FROM scheduled_tasks WHERE id = ?1")?
        .execute(params![id])?;
    Ok(())
}
