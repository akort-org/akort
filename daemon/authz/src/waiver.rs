use akort_proto::v1;
use akort_proto::v1::ScopeCriterionState;
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{DaemonError, invalid};

#[doc(hidden)]
pub struct Ledger {
    #[doc(hidden)]
    pub revision: u64,
    #[doc(hidden)]
    pub scope: v1::LeadScope,
}

#[doc(hidden)]
pub fn criterion_state(criterion: &v1::ScopeCriterion) -> ScopeCriterionState {
    criterion.state()
}

#[doc(hidden)]
pub fn decode_ledger(
    mission_id: &str,
    agent_id: &str,
    revision: i64,
    body: &[u8],
    env: &str,
) -> Result<Ledger, DaemonError> {
    let mut scope = v1::LeadScope::decode(body)?;
    let revision = revision as u64;
    scope.mission_id = mission_id.to_owned();
    scope.agent_id = agent_id.to_owned();
    scope.r#ref = Some(v1::Ref {
        kind: "scope_ledgers".to_owned(),
        id: agent_id.to_owned(),
        revision,
        environment_id: env.to_owned(),
    });
    Ok(Ledger { revision, scope })
}

#[doc(hidden)]
pub fn read_ledger(
    sql: &Connection,
    env: &str,
    mission_id: &str,
    agent_id: &str,
) -> Result<Option<Ledger>, DaemonError> {
    let row: Option<(i64, Vec<u8>)> = sql
        .query_row(
            "SELECT revision, body FROM scope_ledgers WHERE mission_id = ?1 AND agent_id = ?2",
            params![mission_id, agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(revision, body)| decode_ledger(mission_id, agent_id, revision, &body, env))
        .transpose()
}

#[doc(hidden)]
pub fn ledger_key(target: &v1::Target) -> Result<(String, String), DaemonError> {
    match (
        target.mission_id.as_deref().filter(|v| !v.is_empty()),
        target.entity_id.as_deref().filter(|v| !v.is_empty()),
    ) {
        (Some(mission), Some(agent)) => Ok((mission.to_owned(), agent.to_owned())),
        _ => Err(invalid().into()),
    }
}

/// Whether `criteria` waive a criterion or change one `existing` already waived (an identical echo is neither).
#[doc(hidden)]
pub fn touches_waiver_in(
    existing: Option<&v1::LeadScope>,
    criteria: &[v1::ScopeCriterion],
) -> bool {
    criteria.iter().any(|incoming| {
        let current =
            existing.and_then(|scope| scope.criteria.iter().find(|c| c.id == incoming.id));
        current != Some(incoming)
            && (criterion_state(incoming) == ScopeCriterionState::Waived
                || current.is_some_and(|c| criterion_state(c) == ScopeCriterionState::Waived))
    })
}

/// `touches_waiver_in` against the stored ledger addressed by `target`; authz calls this where `ActorKind` is known.
pub fn touches_waiver(
    sql: &Connection,
    env: &str,
    target: &v1::Target,
    criteria: &[v1::ScopeCriterion],
) -> Result<bool, DaemonError> {
    if criteria.is_empty() {
        return Ok(false);
    }
    let existing = match ledger_key(target) {
        Ok((mission_id, agent_id)) => read_ledger(sql, env, &mission_id, &agent_id)?,
        Err(_) => None,
    };
    Ok(touches_waiver_in(
        existing.as_ref().map(|ledger| &ledger.scope),
        criteria,
    ))
}

/// Authz gate for actors without waiver standing; fails closed without a ledger connection.
pub fn deny_waiver(
    sql: Option<&Connection>,
    target: &v1::Target,
    criteria: &[v1::ScopeCriterion],
    message: &'static str,
) -> Result<(), tonic::Status> {
    if criteria.is_empty() {
        return Ok(());
    }
    let touches = sql.map_or(Ok(true), |sql| {
        touches_waiver(sql, &target.environment_id, target, criteria)
    });
    match touches {
        Ok(false) => Ok(()),
        Ok(true) | Err(_) => Err(tonic::Status::permission_denied(message)),
    }
}
