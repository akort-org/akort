//! Model approvals bound to an exact spawn.

use rusqlite::{Connection, params};

use crate::error::DaemonError;

/// The revision of the built-in default policy; explicit rows start above it so they stale default approvals.
pub const IMPLICIT_MODEL_POLICY_REVISION: i64 = 1;

/// The spawn a caller resolved server-side; an approval is consumable only for exactly this tuple and requester.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSpawn<'a> {
    pub role: &'a str,
    pub route_spec: &'a str,
    pub selected_model: &'a str,
    pub reasoning_effort: &'a str,
    pub account_id: &'a str,
    pub account_generation: i64,
    pub policy_revision: i64,
    pub requester_mission_id: &'a str,
    pub requester_agent_id: &'a str,
}

/// Moves a `once` approval to `used` only when it binds exactly `spawn`, the requester and both epochs are current.
pub fn consume_model_approval(
    conn: &Connection,
    approval_id: &str,
    spawn: &ResolvedSpawn<'_>,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    if spawn.requester_mission_id.is_empty()
        || spawn.requester_agent_id.is_empty()
        || spawn.policy_revision < IMPLICIT_MODEL_POLICY_REVISION
        || spawn.account_generation < 1
    {
        return Ok(false);
    }
    let changed = conn.execute(
        "UPDATE model_approval_bindings AS b SET state = 'used', used_at_ms = ?11
         WHERE b.approval_id = ?1 AND b.state = 'approved' AND b.scope = 'once'
           AND b.requester_mission_id = ?9 AND b.requester_agent_id = ?10
           AND b.requester_mission_id <> '' AND b.requester_agent_id <> ''
           AND b.role = ?2 AND b.route_spec = ?3 AND b.selected_model = ?4
           AND b.reasoning_effort = ?5 AND b.account_id = ?6
           AND b.account_generation = ?7 AND b.policy_revision = ?8
           AND ?7 = (SELECT a.generation FROM account_sources a
                     WHERE a.account_id = ?6 AND a.enabled = 1)
           AND (
             (?8 = ?12 AND NOT EXISTS (SELECT 1 FROM model_approval_policies p
                                       WHERE p.role = ?2 AND p.model = ?4))
             OR (?8 > ?12 AND ?8 = (SELECT p.policy_revision FROM model_approval_policies p
                                    WHERE p.role = ?2 AND p.model = ?4))
           )",
        params![
            approval_id,
            spawn.role,
            spawn.route_spec,
            spawn.selected_model,
            spawn.reasoning_effort,
            spawn.account_id,
            spawn.account_generation,
            spawn.policy_revision,
            spawn.requester_mission_id,
            spawn.requester_agent_id,
            now_ms,
            IMPLICIT_MODEL_POLICY_REVISION,
        ],
    )?;
    Ok(changed == 1)
}

/// Verifies an active model approval grant (`mission` or `role` scope) against the exact spawn and live epochs.
pub fn verify_model_approval_grant(
    conn: &Connection,
    grant_id: &str,
    scope: &str,
    mission_id: Option<&str>,
    spawn: &ResolvedSpawn<'_>,
) -> Result<bool, DaemonError> {
    if spawn.requester_mission_id.is_empty()
        || spawn.requester_agent_id.is_empty()
        || spawn.policy_revision < IMPLICIT_MODEL_POLICY_REVISION
        || spawn.account_generation < 1
    {
        return Ok(false);
    }
    let matches_scope = match scope {
        "mission" => mission_id == Some(spawn.requester_mission_id),
        "role" => mission_id.is_none(),
        _ => false,
    };
    if !matches_scope {
        return Ok(false);
    }
    let matched = conn
        .prepare_cached(
            "SELECT EXISTS (
               SELECT 1 FROM model_approval_grants AS g
               WHERE g.grant_id = ?1 AND g.scope = ?2 AND g.revoked_at_ms IS NULL
                 AND ((?2 = 'mission' AND g.mission_id = ?3)
                      OR (?2 = 'role' AND g.mission_id IS NULL))
                 AND g.role = ?4 AND g.route_spec = ?5 AND g.selected_model = ?6
                 AND g.reasoning_effort = ?7 AND g.account_id = ?8
                 AND g.account_generation = ?9 AND g.policy_revision = ?10
                 AND ?9 = (SELECT a.generation FROM account_sources a
                           WHERE a.account_id = ?8 AND a.enabled = 1)
                 AND (
                   (?10 = ?11 AND NOT EXISTS (SELECT 1 FROM model_approval_policies p
                                              WHERE p.role = ?4 AND p.model = ?6))
                   OR (?10 > ?11 AND ?10 = (SELECT p.policy_revision FROM model_approval_policies p
                                            WHERE p.role = ?4 AND p.model = ?6))
                 )
             )",
        )?
        .query_row(
            params![
                grant_id,
                scope,
                mission_id,
                spawn.role,
                spawn.route_spec,
                spawn.selected_model,
                spawn.reasoning_effort,
                spawn.account_id,
                spawn.account_generation,
                spawn.policy_revision,
                IMPLICIT_MODEL_POLICY_REVISION,
            ],
            |row| row.get::<_, bool>(0),
        )?;
    Ok(matched)
}

/// SQL bounds `home_path` portably; absoluteness is platform-specific (drive letters, UNC), so it is checked here.
pub fn validate_account_home(home_path: &str) -> Result<(), DaemonError> {
    akort_proto::validate_account_home_path(home_path)
        .map_err(|error| DaemonError::Invalid(format!("account home {home_path:?}: {error}")))
}
