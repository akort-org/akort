//! Thread read grants and lane completion witnesses.

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::DaemonError;

/// An owner-issued, read-only grant letting one principal or agent read a thread in another mission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadReadGrant {
    pub grant_id: String,
    pub grantor_principal: String,
    pub grantee_kind: String,
    pub grantee_id: String,
    pub target_thread_id: String,
    pub target_mission_id: String,
    pub created_at_ms: i64,
}

pub fn insert_thread_read_grant(
    conn: &Connection,
    grant: &ThreadReadGrant,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
           target_thread_id, target_mission_id, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            grant.grant_id,
            grant.grantor_principal,
            grant.grantee_kind,
            grant.grantee_id,
            grant.target_thread_id,
            grant.target_mission_id,
            grant.created_at_ms,
        ],
    )?;
    Ok(())
}

pub fn active_thread_read_grant(
    conn: &Connection,
    grantee_kind: &str,
    grantee_id: &str,
    target_thread_id: &str,
) -> Result<Option<ThreadReadGrant>, DaemonError> {
    Ok(conn
        .query_row(
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms
             FROM thread_read_grants
             WHERE grantee_kind = ?1 AND grantee_id = ?2 AND target_thread_id = ?3
               AND revoked_at_ms IS NULL",
            params![grantee_kind, grantee_id, target_thread_id],
            |row| {
                Ok(ThreadReadGrant {
                    grant_id: row.get(0)?,
                    grantor_principal: row.get(1)?,
                    grantee_kind: row.get(2)?,
                    grantee_id: row.get(3)?,
                    target_thread_id: row.get(4)?,
                    target_mission_id: row.get(5)?,
                    created_at_ms: row.get(6)?,
                })
            },
        )
        .optional()?)
}

/// Returns false when the grant is unknown or already revoked.
pub fn revoke_thread_read_grant(
    conn: &Connection,
    grant_id: &str,
    revoked_by: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let changed = conn.execute(
        "UPDATE thread_read_grants SET revoked_at_ms = ?2, revoked_by = ?3
         WHERE grant_id = ?1 AND revoked_at_ms IS NULL",
        params![grant_id, now_ms, revoked_by],
    )?;
    Ok(changed == 1)
}

/// The F165 red-before-green record; the proto `RedBeforeGreen` message mirrors these fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCompletionWitness {
    pub plan_id: String,
    pub node_id: String,
    pub attempt: i64,
    pub test_command: String,
    pub test_ids: Vec<String>,
    pub red_at_sha: String,
    pub red_exit_code: i64,
    pub red_output_digest: String,
    pub red_excerpt: String,
    pub green_at_sha: String,
    pub green_exit_code: i64,
    pub green_output_digest: String,
    pub green_excerpt: String,
    pub head_sha: String,
    pub diffstat: String,
    pub tests_passed: i64,
    pub tests_failed: i64,
    pub recorded_at: i64,
}

pub fn record_lane_completion_witness(
    conn: &Connection,
    witness: &LaneCompletionWitness,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt,
           green_at_sha, green_exit_code, green_output_digest, green_excerpt,
           head_sha, diffstat, tests_passed, tests_failed, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            witness.plan_id,
            witness.node_id,
            witness.attempt,
            witness.test_command,
            serde_json::to_string(&witness.test_ids)?,
            witness.red_at_sha,
            witness.red_exit_code,
            witness.red_output_digest,
            witness.red_excerpt,
            witness.green_at_sha,
            witness.green_exit_code,
            witness.green_output_digest,
            witness.green_excerpt,
            witness.head_sha,
            witness.diffstat,
            witness.tests_passed,
            witness.tests_failed,
            witness.recorded_at,
        ],
    )?;
    Ok(())
}

pub fn read_lane_completion_witness(
    conn: &Connection,
    plan_id: &str,
    node_id: &str,
    attempt: i64,
) -> Result<Option<LaneCompletionWitness>, DaemonError> {
    let row = conn
        .query_row(
            "SELECT test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt,
                    green_at_sha, green_exit_code, green_output_digest, green_excerpt,
                    head_sha, diffstat, tests_passed, tests_failed, recorded_at
             FROM lane_completion_witnesses WHERE plan_id = ?1 AND node_id = ?2 AND attempt = ?3",
            params![plan_id, node_id, attempt],
            |row| {
                let test_ids: String = row.get(1)?;
                Ok((
                    test_ids,
                    LaneCompletionWitness {
                        plan_id: plan_id.to_owned(),
                        node_id: node_id.to_owned(),
                        attempt,
                        test_command: row.get(0)?,
                        test_ids: Vec::new(),
                        red_at_sha: row.get(2)?,
                        red_exit_code: row.get(3)?,
                        red_output_digest: row.get(4)?,
                        red_excerpt: row.get(5)?,
                        green_at_sha: row.get(6)?,
                        green_exit_code: row.get(7)?,
                        green_output_digest: row.get(8)?,
                        green_excerpt: row.get(9)?,
                        head_sha: row.get(10)?,
                        diffstat: row.get(11)?,
                        tests_passed: row.get(12)?,
                        tests_failed: row.get(13)?,
                        recorded_at: row.get(14)?,
                    },
                ))
            },
        )
        .optional()?;
    row.map(|(test_ids, witness)| {
        Ok(LaneCompletionWitness {
            test_ids: serde_json::from_str(&test_ids)?,
            ..witness
        })
    })
    .transpose()
}
