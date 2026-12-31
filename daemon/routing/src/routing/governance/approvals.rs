use super::*;

impl ApprovalScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Mission => "mission",
            Self::Role => "role",
        }
    }

    fn parse(scope: &str) -> Option<Self> {
        match scope {
            "once" => Some(Self::Once),
            "mission" => Some(Self::Mission),
            "role" => Some(Self::Role),
            _ => None,
        }
    }
}

pub(super) fn find_binding(
    sql: &Connection,
    role: &str,
    requester_mission_id: &str,
    requester_agent_id: &str,
    tuple: &ApprovalTuple,
) -> Result<Option<(String, BindingState)>, GovernanceError> {
    Ok(sql
        .prepare_cached(
            "SELECT approval_id, state FROM model_approval_bindings
             WHERE role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND scope = 'once'
               AND requester_mission_id = ?8 AND requester_agent_id = ?9
               AND state IN ('pending','approved')
             ORDER BY state = 'pending'
             LIMIT 1",
        )?
        .query_row(
            params![
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
                requester_mission_id,
                requester_agent_id,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .map(|(id, state)| {
            let state = if state == "approved" {
                BindingState::Approved
            } else {
                BindingState::Pending
            };
            (id, state)
        }))
}

/// The live `mission` or `role` grant matching the exact tuple, preferring a mission-scoped grant.
pub(super) fn find_active_grant(
    sql: &Connection,
    role: &str,
    requester_mission_id: &str,
    tuple: &ApprovalTuple,
) -> Result<Option<(String, ApprovalScope)>, GovernanceError> {
    Ok(sql
        .prepare_cached(
            "SELECT grant_id, scope FROM model_approval_grants
             WHERE revoked_at_ms IS NULL
               AND role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND ((scope = 'mission' AND mission_id = ?8)
                    OR (scope = 'role' AND mission_id IS NULL))
             ORDER BY scope = 'role', grant_id
             LIMIT 1",
        )?
        .query_row(
            params![
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
                requester_mission_id,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .and_then(|(id, scope)| ApprovalScope::parse(&scope).map(|scope| (id, scope))))
}

pub(super) fn storage_error(error: crate::error::DaemonError) -> GovernanceError {
    match error {
        crate::error::DaemonError::Sqlite(error) => GovernanceError::Db(error),
        other => {
            tracing::error!(%other, "model approval storage failed");
            GovernanceError::Db(rusqlite::Error::InvalidQuery)
        }
    }
}

pub(super) fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(super) fn owner_card(
    input: &GovernanceInput<'_>,
    approval_id: String,
    tuple: ApprovalTuple,
) -> GovernanceDecision {
    let mut choices = vec![ApprovalChoice::AllowThis {
        model: tuple.selected_model.clone(),
        effort: tuple.reasoning_effort.clone(),
    }];
    if let Some(primary) = input
        .standard_primary_model
        .filter(|primary| !primary.is_empty() && *primary != tuple.selected_model)
    {
        choices.push(ApprovalChoice::UseStandard {
            role: input.role.to_owned(),
            primary_model: primary.to_owned(),
        });
    }
    GovernanceDecision::NeedsOwnerApproval {
        approval_id,
        tuple,
        choices,
        scope: ApprovalScope::Once,
    }
}

/// F215/F224: records a pending `once` binding for its requester; `None` when a concurrent writer holds the live tuple.
pub(super) fn insert_pending(
    sql: &Connection,
    role: &str,
    requester_mission_id: &str,
    requester_agent_id: &str,
    tuple: &ApprovalTuple,
    now_ms: i64,
) -> Result<Option<String>, GovernanceError> {
    let approval_id = uuid::Uuid::now_v7().to_string();
    let inserted = sql
        .prepare_cached(
            "INSERT INTO model_approval_bindings
               (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                account_generation, policy_revision, state, requested_at_ms, requester_mission_id,
                requester_agent_id, scope)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11, 'once')",
        )?
        .execute(params![
            approval_id,
            role,
            tuple.route_spec,
            tuple.selected_model,
            tuple.reasoning_effort,
            tuple.account_id,
            db_int(tuple.account_generation),
            db_int(tuple.policy_revision),
            now_ms,
            requester_mission_id,
            requester_agent_id,
        ]);
    match inserted {
        Ok(_) => Ok(Some(approval_id)),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == ErrorCode::ConstraintViolation =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// The owner's decision on the card's own pending binding, one-shot.
pub fn decide_approval(
    sql: &Connection,
    role: &str,
    approval_id: &str,
    tuple: &ApprovalTuple,
    approve: bool,
    decided_by: &str,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    decide_approval_with_scope(
        sql,
        role,
        approval_id,
        tuple,
        approve,
        ApprovalScope::Once,
        decided_by,
        now_ms,
    )
    .map(|_| ())
}

/// The owner's decision on the card's own pending binding: the id, role and echoed tuple must all match.
/// A binding is decided once; widening to `Mission` or `Role` also issues a reusable grant row in the same savepoint.
#[allow(clippy::too_many_arguments)]
pub fn decide_approval_with_scope(
    sql: &Connection,
    role: &str,
    approval_id: &str,
    tuple: &ApprovalTuple,
    approve: bool,
    scope: ApprovalScope,
    decided_by: &str,
    now_ms: i64,
) -> Result<Option<String>, GovernanceError> {
    let role = exact_id("role", role)?;
    let decided_by = exact_id("decided_by", decided_by)?;
    if !approve {
        let changed = sql
            .prepare_cached(
                "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = ?2, decided_by = ?3
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?4 AND route_spec = ?5
                   AND selected_model = ?6 AND reasoning_effort = ?7 AND account_id = ?8
                   AND account_generation = ?9 AND policy_revision = ?10",
            )?
            .execute(params![
                approval_id,
                now_ms,
                decided_by,
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
            ])?;
        return if changed == 1 {
            Ok(None)
        } else {
            Err(GovernanceError::Stale)
        };
    }
    if !tuple_is_live(sql, role, tuple)? {
        return Err(GovernanceError::Stale);
    }
    if scope == ApprovalScope::Once {
        let changed = sql
            .prepare_cached(
                "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = ?2, decided_by = ?3
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?4 AND route_spec = ?5
                   AND selected_model = ?6 AND reasoning_effort = ?7 AND account_id = ?8
                   AND account_generation = ?9 AND policy_revision = ?10",
            )?
            .execute(params![
                approval_id,
                now_ms,
                decided_by,
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
            ])?;
        return if changed == 1 {
            Ok(None)
        } else {
            Err(GovernanceError::Stale)
        };
    }
    sql.execute_batch("SAVEPOINT decide_approval_scope")?;
    let written = (|| -> Result<String, GovernanceError> {
        let requester_mission_id = sql
            .prepare_cached(
                "SELECT requester_mission_id FROM model_approval_bindings
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?2 AND route_spec = ?3
                   AND selected_model = ?4 AND reasoning_effort = ?5 AND account_id = ?6
                   AND account_generation = ?7 AND policy_revision = ?8",
            )?
            .query_row(
                params![
                    approval_id,
                    role,
                    tuple.route_spec,
                    tuple.selected_model,
                    tuple.reasoning_effort,
                    tuple.account_id,
                    db_int(tuple.account_generation),
                    db_int(tuple.policy_revision),
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or(GovernanceError::Stale)?;
        let changed = sql
            .prepare_cached(
                "UPDATE model_approval_bindings SET state = 'approved', scope = ?2, decided_at_ms = ?3, decided_by = ?4
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?5 AND route_spec = ?6
                   AND selected_model = ?7 AND reasoning_effort = ?8 AND account_id = ?9
                   AND account_generation = ?10 AND policy_revision = ?11",
            )?
            .execute(params![
                approval_id,
                scope.as_str(),
                now_ms,
                decided_by,
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
            ])?;
        if changed != 1 {
            return Err(GovernanceError::Stale);
        }
        let mission_id = (scope == ApprovalScope::Mission).then_some(requester_mission_id.as_str());
        let existing = sql
            .prepare_cached(
                "SELECT grant_id FROM model_approval_grants
                 WHERE revoked_at_ms IS NULL AND scope = ?1 AND mission_id IS ?2
                   AND role = ?3 AND route_spec = ?4 AND selected_model = ?5 AND reasoning_effort = ?6
                   AND account_id = ?7 AND account_generation = ?8 AND policy_revision = ?9
                 ORDER BY grant_id LIMIT 1",
            )?
            .query_row(
                params![
                    scope.as_str(),
                    mission_id,
                    role,
                    tuple.route_spec,
                    tuple.selected_model,
                    tuple.reasoning_effort,
                    tuple.account_id,
                    db_int(tuple.account_generation),
                    db_int(tuple.policy_revision),
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(grant_id) = existing {
            return Ok(grant_id);
        }
        let grant_id = uuid::Uuid::now_v7().to_string();
        sql.prepare_cached(
            "INSERT INTO model_approval_grants
               (grant_id, source_approval_id, scope, mission_id, role, route_spec, selected_model,
                reasoning_effort, account_id, account_generation, policy_revision, granted_by, granted_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?
        .execute(params![
            grant_id,
            approval_id,
            scope.as_str(),
            mission_id,
            role,
            tuple.route_spec,
            tuple.selected_model,
            tuple.reasoning_effort,
            tuple.account_id,
            db_int(tuple.account_generation),
            db_int(tuple.policy_revision),
            decided_by,
            now_ms,
        ])?;
        Ok(grant_id)
    })();
    if written.is_err() {
        sql.execute_batch("ROLLBACK TO decide_approval_scope")?;
    }
    sql.execute_batch("RELEASE decide_approval_scope")?;
    written.map(Some)
}

/// F529: an approval may only land on a tuple whose enabled account generation and policy revision are still current.
fn tuple_is_live(
    sql: &Connection,
    role: &str,
    tuple: &ApprovalTuple,
) -> Result<bool, GovernanceError> {
    let policy = load_policy(sql, role, &tuple.selected_model)?;
    Ok(
        account_generation(sql, &tuple.account_id)? == Some(tuple.account_generation)
            && policy.policy_revision == tuple.policy_revision,
    )
}

/// Revokes a live approval grant; a second revocation is stale.
pub fn revoke_grant(
    sql: &Connection,
    grant_id: &str,
    revoked_by: &str,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    let grant_id = exact_id("grant_id", grant_id)?;
    let revoked_by = exact_id("revoked_by", revoked_by)?;
    let changed = sql
        .prepare_cached(
            "UPDATE model_approval_grants SET revoked_at_ms = ?2, revoked_by = ?3
             WHERE grant_id = ?1 AND revoked_at_ms IS NULL",
        )?
        .execute(params![grant_id, now_ms, revoked_by])?;
    if changed == 1 {
        Ok(())
    } else {
        Err(GovernanceError::Stale)
    }
}
