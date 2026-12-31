use super::*;

/// A provider-reported model that differs from the authorized chain entry; persisted as a guardrail by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutedModelMismatch {
    pub role: String,
    pub authorized_model: String,
    pub executed_model: String,
    pub reasoning_effort: String,
    pub route_spec: String,
    pub account_id: String,
}

/// A strict mismatch is never a value here: it is `Err(GovernanceError::ExecutedModelMismatch)`, so `?` fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutedModelCheck {
    Matches,
    /// A non-strict role proceeds but the discrepancy is still recorded.
    Surfaced(Box<ExecutedModelMismatch>),
}

/// Pure check: exact ids, strict (an `Err`) when the role is a reviewer or the policy gates the model.
pub fn executed_model_check(
    authorized: &GovernanceInput<'_>,
    policy: &EffectivePolicy,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let (role, model) = policy_key(authorized.role, &authorized.route.model_key)?;
    if executed_model == model {
        return Ok(ExecutedModelCheck::Matches);
    }
    let account_id = exact_id("account_id", authorized.dispatch_account_key)?;
    let mismatch = Box::new(ExecutedModelMismatch {
        role: role.to_owned(),
        authorized_model: model.to_owned(),
        executed_model: executed_model.to_owned(),
        reasoning_effort: canonical_effort(authorized.route.effort_key.as_deref())?,
        route_spec: route_spec(
            authorized.route,
            authorized.adapter_key,
            account_id,
            authorized.endpoint_fingerprint,
        )?,
        account_id: account_id.to_owned(),
    });
    if is_strict_role(role) || policy.is_gated() {
        Err(GovernanceError::ExecutedModelMismatch(mismatch))
    } else {
        Ok(ExecutedModelCheck::Surfaced(mismatch))
    }
}

/// Verifies the provider-reported model against the policy captured at dispatch (F228).
pub fn verify_executed_model(
    authorized: &GovernanceInput<'_>,
    dispatched_policy: &EffectivePolicy,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    executed_model_check(authorized, dispatched_policy, executed_model)
}

/// Verifies and persists a mismatch in `guardrail_events`; a strict mismatch is recorded, then fails closed (F218).
pub fn record_executed_model_check(
    tx: &mut crate::storage::Tx,
    mission_id: &str,
    plan_node_id: Option<&str>,
    authorized: &GovernanceInput<'_>,
    dispatched_policy: &EffectivePolicy,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let outcome = executed_model_check(authorized, dispatched_policy, executed_model);
    let mismatch = match &outcome {
        Ok(ExecutedModelCheck::Surfaced(mismatch)) => mismatch,
        Err(GovernanceError::ExecutedModelMismatch(mismatch)) => mismatch,
        _ => return outcome,
    };
    let event = GuardrailEvent {
        mission_id: mission_id.to_owned(),
        kind: GuardrailKind::ExecutedModelMismatch,
        plan_node_id: plan_node_id.map(str::to_owned),
        detail: serde_json::to_string(mismatch).ok(),
    };
    crate::telemetry::record_guardrail(tx, &event).map_err(|rejection| {
        tracing::error!(?rejection, "executed model mismatch guardrail write failed");
        GovernanceError::Db(rusqlite::Error::InvalidQuery)
    })?;
    outcome
}
