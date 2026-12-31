use super::*;

fn assess(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
) -> Result<Assessment, GovernanceError> {
    let (role, model) = policy_key(input.role, &input.route.model_key)?;
    let requester_mission_id = exact_id("requester.mission_id", input.requester.mission_id)?;
    let requester_agent_id = exact_id("requester.agent_id", input.requester.agent_id)?;
    let account_id = exact_id("account_id", input.dispatch_account_key)?;
    let account = match live_account(sql, live, account_id)? {
        Ok(account) => account,
        Err(reason) => return Ok(Assessment::Reject(reason)),
    };
    ApprovalTuple::for_input(input, 1, 1)?;
    let policy = load_policy(sql, role, model)?;
    match approval_requirement(input, &policy, account) {
        Err(reason) => return Ok(Assessment::Reject(reason)),
        Ok(false) => return Ok(Assessment::Admit),
        Ok(true) => {}
    }
    let Some(generation) = account_generation(sql, account_id)? else {
        return Ok(Assessment::Reject(RejectReason::AccountNotRegistered));
    };
    let tuple = ApprovalTuple::for_input(input, generation, policy.policy_revision)?;
    if let Some((grant_id, scope)) = find_active_grant(sql, role, requester_mission_id, &tuple)? {
        return Ok(Assessment::Approved(ApprovedDispatch {
            approval_id: grant_id,
            scope,
            tuple,
        }));
    }
    Ok(
        match find_binding(sql, role, requester_mission_id, requester_agent_id, &tuple)? {
            Some((approval_id, BindingState::Approved)) => Assessment::Approved(ApprovedDispatch {
                approval_id,
                scope: ApprovalScope::Once,
                tuple,
            }),
            Some((id, BindingState::Pending)) => Assessment::Pending(id, tuple),
            None => Assessment::Unrequested(tuple),
        },
    )
}

/// Whether `evaluate` would admit the dispatch now, decided without asking the owner or writing anything.
pub fn would_admit(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
) -> Result<bool, GovernanceError> {
    Ok(matches!(
        assess(sql, input, live)?,
        Assessment::Admit | Assessment::Approved(_)
    ))
}

/// Finds the `v1::Model` row for `(harness_key, model_key)` on `execution_env`, preferring a host-specific row.
fn find_model_for_env<'a>(
    state: &'a DaemonState,
    harness_key: &str,
    model_key: &str,
    execution_env: &str,
) -> Option<&'a v1::Model> {
    let matches_exact = |row: &&v1::Model| {
        row.harness_key == harness_key
            && row.model_key == model_key
            && row.host_environment_id == execution_env
    };
    let matches_local = |row: &&v1::Model| {
        row.harness_key == harness_key
            && row.model_key == model_key
            && (row.host_environment_id.is_empty() || row.host_environment_id == execution_env)
    };
    let own = format!("{harness_key}:{execution_env}/{model_key}");
    if let Some(row) = state.get::<v1::Model>(&own).filter(matches_exact) {
        return Some(row);
    }
    let plain = format!("{harness_key}/{model_key}");
    if let Some(row) = state.get::<v1::Model>(&plain).filter(matches_local) {
        return Some(row);
    }
    let mut fallback = None;
    for row in state.rows::<v1::Model>().values() {
        if row.harness_key != harness_key || row.model_key != model_key {
            continue;
        }
        if row.host_environment_id == execution_env {
            return Some(row);
        }
        if row.host_environment_id.is_empty() {
            fallback = Some(row);
        }
    }
    fallback
}

/// Why the route's effort cannot be honoured; `None` when it names none or its model advertises it.
pub fn effort_refusal(
    state: &DaemonState,
    route: &v1::RouteTarget,
    execution_env: &str,
) -> Option<&'static str> {
    let effort = route.effort_key.as_deref().unwrap_or_default();
    if effort.is_empty() {
        return None;
    }
    let Some(model) =
        find_model_for_env(state, &route.harness_key, &route.model_key, execution_env)
    else {
        return Some("the route's model is not known on this host");
    };
    if model
        .effort_keys
        .iter()
        .any(|advertised| advertised == effort)
    {
        None
    } else {
        Some("the model does not advertise this reasoning effort")
    }
}

/// The single governance gate for every new pin; records a pending binding when the owner must decide.
pub fn evaluate(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
    now_ms: i64,
) -> Result<GovernanceDecision, GovernanceError> {
    for _ in 0..2 {
        let decision = match assess(sql, input, live)? {
            Assessment::Admit => GovernanceDecision::Admit { approval: None },
            Assessment::Approved(approval) => GovernanceDecision::Admit {
                approval: Some(approval),
            },
            Assessment::Pending(id, tuple) => owner_card(input, id, tuple),
            Assessment::Unrequested(tuple) => {
                match insert_pending(
                    sql,
                    input.role,
                    input.requester.mission_id,
                    input.requester.agent_id,
                    &tuple,
                    now_ms,
                )? {
                    Some(id) => owner_card(input, id, tuple),
                    None => continue,
                }
            }
            Assessment::Reject(reason) => GovernanceDecision::Reject(reason),
        };
        return Ok(decision);
    }
    Err(GovernanceError::Stale)
}

/// Runs immediately before dispatch, inside the delivery fence (`harness::session_store::revalidate_delivery`) and
/// the same Tx: re-reads policy, account generation and `live` quota/eligibility, then consumes the exact handed-out
/// approval or verifies its active grant. Ungated dispatches pass `None` and are still re-checked for eligibility and quota.
pub fn recheck_before_dispatch(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
    approval: Option<&ApprovedDispatch>,
    now_ms: i64,
) -> Result<EffectivePolicy, GovernanceError> {
    let (role, model) = policy_key(input.role, &input.route.model_key)?;
    let requester_mission_id = exact_id("requester.mission_id", input.requester.mission_id)?;
    let requester_agent_id = exact_id("requester.agent_id", input.requester.agent_id)?;
    let account_id = exact_id("account_id", input.dispatch_account_key)?;
    let account = live_account(sql, live, account_id)?.map_err(GovernanceError::Rejected)?;
    ApprovalTuple::for_input(input, 1, 1)?;
    let policy = load_policy(sql, role, model)?;
    match approval_requirement(input, &policy, account) {
        Err(reason) => return Err(GovernanceError::Rejected(reason)),
        Ok(false) if approval.is_none() => return Ok(policy),
        _ => {}
    }
    let current = match (assess(sql, input, live)?, approval) {
        (Assessment::Reject(reason), _) => return Err(GovernanceError::Rejected(reason)),
        (Assessment::Admit, None) => return Ok(policy),
        (Assessment::Approved(current), Some(handed)) if current == *handed => current,
        _ => return Err(GovernanceError::Stale),
    };
    let tuple = &current.tuple;
    let spawn = ResolvedSpawn {
        role,
        route_spec: &tuple.route_spec,
        selected_model: &tuple.selected_model,
        reasoning_effort: &tuple.reasoning_effort,
        account_id: &tuple.account_id,
        account_generation: i64::try_from(tuple.account_generation).unwrap_or(i64::MAX),
        policy_revision: i64::try_from(tuple.policy_revision).unwrap_or(i64::MAX),
        requester_mission_id,
        requester_agent_id,
    };
    let valid = match current.scope {
        ApprovalScope::Once => consume_model_approval(sql, &current.approval_id, &spawn, now_ms)
            .map_err(storage_error)?,
        ApprovalScope::Mission => verify_model_approval_grant(
            sql,
            &current.approval_id,
            "mission",
            Some(requester_mission_id),
            &spawn,
        )
        .map_err(storage_error)?,
        ApprovalScope::Role => {
            verify_model_approval_grant(sql, &current.approval_id, "role", None, &spawn)
                .map_err(storage_error)?
        }
    };
    if valid {
        Ok(policy)
    } else {
        Err(GovernanceError::Stale)
    }
}

#[cfg(test)]
mod effort_tests;
