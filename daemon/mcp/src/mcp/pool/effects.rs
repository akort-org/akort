use akort_daemon_authz::authz::{self, ActorKind};
use akort_daemon_mission::harness::session_store::{self, Admission};
use akort_proto::v1;
use rusqlite::params;

use super::claim::{ClaimOutcome, SettleVerdict};
use super::grants::{committed_server_violation, tool_approval_required};
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp_config::ExternalMcpServerSpec;

/// The agent's dispatch fence: a continuation keeps `turn_id` but advances `turn_generation`.
fn current_turn(tx: &crate::storage::Tx<'_>, agent_id: &str) -> (String, u64) {
    let meta = tx.internal_ref().agents.get(agent_id);
    let turn_id = meta
        .map(|m| m.turn_id.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("mcp-turn-{agent_id}"));
    (turn_id, meta.map_or(0, |m| m.turn_generation))
}

fn settle_fence_violation(
    tx: &crate::storage::Tx<'_>,
    actor: &Actor,
    claim: &ExternalEffectClaim,
) -> Option<(v1::IssueCode, &'static str)> {
    if authz::verify_actor_active_in_tx(tx.sql, tx.state(), actor).is_err() {
        return Some((v1::IssueCode::PermissionDenied, "revoked"));
    }
    let (turn_id, turn_generation) = current_turn(tx, &claim.agent_id);
    if turn_id != claim.turn_id {
        return Some((v1::IssueCode::StaleTurn, "turn_changed"));
    }
    if turn_generation != claim.turn_generation {
        return Some((v1::IssueCode::StaleTurn, "attempt_superseded"));
    }
    committed_server_violation(
        tx,
        &claim.agent_id,
        &claim.server_key,
        claim.server_generation,
    )
}

fn record_tool_result(
    tx: &crate::storage::Tx<'_>,
    claim: &ExternalEffectClaim,
    tool_key: &str,
    outcome: &str,
) -> Result<(), crate::error::Rejection> {
    tx.sql
        .execute(
            "INSERT OR REPLACE INTO tool_results (turn_id, call_id, agent_id, tool_key, executed_on, outcome, pin_generation, committed_cursor, session_gen, mcp_session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                claim.turn_id,
                claim.call_id,
                claim.agent_id,
                tool_key,
                tx.env,
                outcome,
                claim.pin_generation as i64,
                tx.next_cursor as i64,
                claim.session_gen,
                claim.mcp_session_id,
            ],
        )
        .map(|_| ())
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
}

#[derive(Clone)]
pub(super) struct ExternalEffectClaim {
    effect_key: String,
    turn_id: String,
    turn_generation: u64,
    call_id: String,
    agent_id: String,
    owner_epoch: u64,
    pin_generation: u64,
    server_key: String,
    server_generation: u64,
    /// The agent's live session generation at claim time; `None` when it has no open session.
    session_gen: Option<i64>,
    mcp_session_id: Option<String>,
}

pub(super) async fn claim_external_tool_effect(
    daemon: &AkortDaemon,
    actor: &Actor,
    spec: &ExternalMcpServerSpec,
    call_id: &str,
    mcp_session_id: Option<String>,
) -> Result<ExternalEffectClaim, McpError> {
    let ActorKind::Agent {
        agent_id,
        mission_id,
        owner_epoch,
        pin_generation,
        ..
    } = &actor.kind
    else {
        return Err(McpError::Internal(
            "only agents take external tool claims".into(),
        ));
    };
    let actor_clone = actor.clone();
    let aid = agent_id.clone();
    let mid = mission_id.clone();
    let epoch = *owner_epoch;
    let pin_gen = *pin_generation;
    let cid = call_id.to_owned();
    let (server_key, server_generation) = (spec.server_key.clone(), spec.generation);
    let spec = spec.clone();

    daemon
        .host(move |tx| {
            if let Err(status) = authz::verify_actor_active_in_tx(tx.sql, tx.state(), &actor_clone)
            {
                let code = match status.code() {
                    tonic::Code::PermissionDenied => v1::IssueCode::PermissionDenied,
                    _ => v1::IssueCode::InvalidArgument,
                };
                return Err(crate::error::issue(code));
            }
            if session_store::admission(tx, &aid) != Admission::Admit {
                return Ok(Err(McpError::unavailable(crate::daemon::AGENT_NOT_ADMITTING)));
            }
            if let Some((code, _)) =
                committed_server_violation(tx, &aid, &server_key, server_generation)
            {
                return Err(crate::error::issue(code));
            }
            if tool_approval_required(tx.state(), &aid, &spec) {
                return Err(crate::error::issue(v1::IssueCode::GateBlocked));
            }
            let (turn_id, turn_generation) = current_turn(tx, &aid);
            let session_gen = session_store::live_session(tx, &aid)
                .ok()
                .flatten()
                .map(|handle| handle.session_gen);
            let effect_key = format!("mcp-ext:{turn_id}:{cid}");
            tx.sql
                .execute(
                    "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor)
                     VALUES (?1, ?2, 'agents', ?3, ?4, 'claimed', ?5)",
                    params![effect_key, mid, aid, epoch as i64, tx.next_cursor as i64],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(Ok(ExternalEffectClaim {
                effect_key,
                turn_id,
                turn_generation,
                call_id: cid,
                agent_id: aid,
                owner_epoch: epoch,
                pin_generation: pin_gen,
                server_key,
                server_generation,
                session_gen,
                mcp_session_id,
            }))
        })
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))?
}

/// Settles under the writer: the result and its spill commit only if authz and the dispatch fence still hold.
pub(super) async fn settle_external_tool_effect(
    daemon: &AkortDaemon,
    actor: Actor,
    claim: ExternalEffectClaim,
    tool_key: String,
    outcome: ClaimOutcome,
) -> Result<SettleVerdict, McpError> {
    use rusqlite::OptionalExtension;
    let sql_err = |_| crate::error::issue(v1::IssueCode::Unsupported);
    daemon
        .host(move |tx| {
            let ledger_state: Option<String> = tx
                .sql
                .query_row(
                    "SELECT state FROM effect_ledger WHERE effect_key = ?1 AND claim_generation = ?2",
                    params![claim.effect_key, claim.owner_epoch as i64],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            if ledger_state.as_deref() != Some("claimed") {
                return Ok(SettleVerdict::AlreadySettled);
            }
            let refusal = match &outcome {
                ClaimOutcome::Release(_) => None,
                ClaimOutcome::Failed(_) | ClaimOutcome::Completed { .. } => {
                    settle_fence_violation(tx, &actor, &claim)
                }
            };
            let (ledger_outcome, verdict) = match (outcome, refusal) {
                (ClaimOutcome::Release(reason), _) => {
                    (format!("released:{reason}"), SettleVerdict::Released)
                }
                (_, Some((code, reason))) => {
                    (format!("released:{reason}"), SettleVerdict::Refused(code))
                }
                (ClaimOutcome::Failed(result), None) => {
                    record_tool_result(tx, &claim, &tool_key, &result)?;
                    (result, SettleVerdict::Written(None))
                }
                (ClaimOutcome::Completed { is_error, spill }, None) => {
                    let (payload, artifact_ref) = spill.commit(tx);
                    let result = if is_error {
                        "err:tool_error".to_owned()
                    } else if let Some(art) = &artifact_ref {
                        format!("ok:spilled:{}", art.id)
                    } else {
                        "ok:inline".to_owned()
                    };
                    record_tool_result(tx, &claim, &tool_key, &result)?;
                    (result, SettleVerdict::Written(Some((payload, artifact_ref))))
                }
            };
            tx.sql
                .execute(
                    "UPDATE effect_ledger SET state = 'settled', outcome = ?2, settled_cursor = ?3
                     WHERE effect_key = ?1 AND claim_generation = ?4 AND state = 'claimed'",
                    params![
                        claim.effect_key,
                        ledger_outcome,
                        tx.next_cursor as i64,
                        claim.owner_epoch as i64,
                    ],
                )
                .map_err(sql_err)?;
            Ok(verdict)
        })
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))
}
