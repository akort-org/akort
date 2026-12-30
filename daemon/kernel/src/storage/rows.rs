//! Commit-DAG outcome rows.

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::DaemonError;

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
