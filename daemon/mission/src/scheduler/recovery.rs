use akort_proto::v1;
use akort_proto::v1::{
    AccountHealth, AccountLifecycleStatus as Status, AgentState, ErrorClass, IssueCode,
    RecoveryOutcomeStatus,
};
use rusqlite::{OptionalExtension, params};

use super::accounts::MAX_RESUME_SELECTION;
use super::pin::continue_turn;
use crate::clock::{digest_hex, ts};
use crate::error::{invalid, issue, not_found};
use crate::mission::{completion, mission_of_agent, pause_phase, refresh_mission, set_agent_state};
use crate::state::{account_health, account_status, agent_state};
use crate::storage::Tx;

fn batch_unresolved(tx: &Tx, recovery_id: &str) -> (u64, u64) {
    let prefix = format!("{recovery_id}/");
    let (mut total, mut unresolved) = (0, 0);
    for (_, lead) in tx
        .rows::<v1::RecoveryLeadEntry>()
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
    {
        total += 1;
        if lead.unresolved {
            unresolved += 1;
        }
    }
    (total, unresolved)
}

fn touch_batch(tx: &mut Tx, recovery_id: &str) {
    let (total, unresolved) = batch_unresolved(tx, recovery_id);
    let mut batch = tx
        .get::<v1::RecoveryBatch>(recovery_id)
        .cloned()
        .unwrap_or_else(|| v1::RecoveryBatch {
            recovery_id: recovery_id.to_owned(),
            created_at: Some(ts(tx.now)),
            ..Default::default()
        });
    batch.revision += 1;
    batch.total_leads = total;
    batch.unresolved_count = unresolved;
    tx.put(batch);
}

const OUTAGE_PAUSE_REASON: &str = "paused after repeated outages";

/// Retry budget exhausted: checkpoint-stop the leads as recovery-paused and publish their batch.
#[doc(hidden)]
pub fn recovery_pause(
    tx: &mut Tx,
    recovery_id: &str,
    lead_ids: &[String],
) -> Result<v1::RecoveryBatch, crate::error::Rejection> {
    if lead_ids.is_empty() {
        return Err(invalid());
    }
    for lead_id in lead_ids {
        if tx.get::<v1::Agent>(lead_id).is_none() {
            return Err(not_found());
        }
        let why = Some(OUTAGE_PAUSE_REASON.to_owned());
        completion::finish(tx, lead_id, AgentState::Stopped, why)?;
        if let Some(meta) = tx.internal().agents.get_mut(lead_id) {
            meta.recovery_paused = true;
        }
        tx.put(v1::RecoveryLeadEntry {
            recovery_id: recovery_id.to_owned(),
            lead_id: lead_id.clone(),
            unresolved: true,
            last_outcome: None,
        });
        touch_batch(tx, recovery_id);
        if let Some(mission_id) = mission_of_agent(tx.state(), lead_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    tx.get::<v1::RecoveryBatch>(recovery_id)
        .cloned()
        .ok_or_else(not_found)
}

fn outcome(
    lead_id: &str,
    status: RecoveryOutcomeStatus,
    class: Option<ErrorClass>,
    detail: &str,
) -> v1::RecoveryLeadOutcome {
    v1::RecoveryLeadOutcome {
        lead_id: lead_id.to_owned(),
        status: Some(status as i32),
        error_class: class.map(|c| c as i32),
        detail: detail.chars().take(256).collect(),
    }
}

fn decide_lead(tx: &mut Tx, recovery_id: &str, lead_id: &str) -> v1::RecoveryLeadOutcome {
    use RecoveryOutcomeStatus as S;
    let key = format!("{recovery_id}/{lead_id}");
    let Some(entry) = tx.get::<v1::RecoveryLeadEntry>(&key).cloned() else {
        return outcome(
            lead_id,
            S::RecoveryOutcomeSkipped,
            None,
            "not a member of this recovery batch",
        );
    };
    if !entry.unresolved {
        return outcome(lead_id, S::RecoveryOutcomeSkipped, None, "already resumed");
    }
    let Some(agent) = tx.get::<v1::Agent>(lead_id).cloned() else {
        return outcome(lead_id, S::RecoveryOutcomeSkipped, None, "superseded");
    };
    let meta = tx
        .internal_ref()
        .agents
        .get(lead_id)
        .cloned()
        .unwrap_or_default();
    let result = if meta.explicit_stop
        || !meta.recovery_paused
        || agent_state(&agent) != Some(AgentState::Stopped)
    {
        if meta.explicit_stop {
            outcome(
                lead_id,
                S::RecoveryOutcomeStillPaused,
                None,
                "explicit stop requires its own resume",
            )
        } else {
            outcome(
                lead_id,
                S::RecoveryOutcomeSkipped,
                None,
                "no longer recovery-paused",
            )
        }
    } else if tx
        .get::<v1::Mission>(&meta.mission_id)
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live)
    {
        outcome(
            lead_id,
            S::RecoveryOutcomeStillPaused,
            None,
            "Pause Tree is in effect",
        )
    } else {
        let blocked = tx.get::<v1::Pin>(lead_id).and_then(|pin| {
            let account = tx.get::<v1::Account>(&pin.account_key)?;
            match (account_status(account), account_health(account)) {
                (Some(Status::AccountStatusCooldown), _) => Some(ErrorClass::MacroQuotaExhausted),
                (_, Some(AccountHealth::Unhealthy)) => Some(ErrorClass::ProviderOutage),
                _ => None,
            }
        });
        match blocked {
            Some(class) => outcome(
                lead_id,
                S::RecoveryOutcomeFailedRetryable,
                Some(class),
                "pinned account is not healthy yet",
            ),
            None if set_agent_state(tx, lead_id, AgentState::Running).is_err() => outcome(
                lead_id,
                S::RecoveryOutcomeFailedRetryable,
                None,
                "agent state write rejected",
            ),
            None => {
                continue_turn(tx, lead_id);
                if let Some(meta) = tx.internal().agents.get_mut(lead_id) {
                    meta.recovery_paused = false;
                }
                tx.enqueue(
                    format!("resume:{recovery_id}:{lead_id}"),
                    "resume",
                    ("agents", lead_id),
                    Vec::new(),
                );
                if !meta.mission_id.is_empty() {
                    refresh_mission(tx, &meta.mission_id);
                }
                outcome(
                    lead_id,
                    S::RecoveryOutcomeResumed,
                    None,
                    "continuation committed",
                )
            }
        }
    };
    let resumed = result.status == Some(S::RecoveryOutcomeResumed as i32);
    tx.put(v1::RecoveryLeadEntry {
        recovery_id: recovery_id.to_owned(),
        lead_id: lead_id.to_owned(),
        unresolved: entry.unresolved && !resumed,
        last_outcome: Some(result.clone()),
    });
    touch_batch(tx, recovery_id);
    result
}

/// Durable `ResumeAll`: one attempt per `(recovery_id, idempotency_key)`; identical retries read the
/// saved outcomes without dispatch, a changed selection under the same key conflicts.
#[doc(hidden)]
pub fn resume_all(
    tx: &mut Tx,
    actor: &str,
    request: &v1::ResumeAllRequest,
) -> Result<Vec<v1::RecoveryLeadOutcome>, crate::error::Rejection> {
    akort_proto::parse_request_id("idempotency_key", &request.idempotency_key)
        .map_err(|_| invalid())?;
    if request.lead_ids.is_empty() || request.lead_ids.len() > MAX_RESUME_SELECTION {
        return Err(invalid());
    }
    let mut seen = std::collections::BTreeSet::new();
    if !request
        .lead_ids
        .iter()
        .all(|id| !id.is_empty() && seen.insert(id.as_str()))
    {
        return Err(invalid());
    }
    let selection = serde_json::to_string(&request.lead_ids).map_err(|_| invalid())?;
    let digest = digest_hex(&[selection.as_bytes()]);
    let saved: Option<(String, String)> = tx
        .sql
        .query_row(
            "SELECT actor, selection_digest FROM recovery_attempts WHERE recovery_id = ?1 AND idempotency_key = ?2",
            params![request.recovery_id, request.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some((saved_actor, saved_digest)) = saved {
        if saved_actor != actor || saved_digest != digest {
            return Err(issue(IssueCode::IdempotencyConflict));
        }
        return load_outcomes(tx.sql, &request.recovery_id, &request.idempotency_key)
            .map_err(|_| issue(IssueCode::Unsupported));
    }
    if tx.get::<v1::RecoveryBatch>(&request.recovery_id).is_none() {
        return Err(not_found());
    }
    let mut outcomes = Vec::with_capacity(request.lead_ids.len());
    for lead_id in &request.lead_ids {
        outcomes.push(decide_lead(tx, &request.recovery_id, lead_id));
    }
    let remaining = tx
        .get::<v1::RecoveryBatch>(&request.recovery_id)
        .map(|batch| batch.unresolved_count)
        .unwrap_or_default();
    let cursor = tx.next_cursor as i64;
    let store = || -> Result<(), rusqlite::Error> {
        tx.sql.execute(
            "INSERT INTO recovery_attempts (recovery_id, idempotency_key, actor, selection_digest, selection, remaining_unresolved, outcome_count, committed_cursor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                request.recovery_id,
                request.idempotency_key,
                actor,
                digest,
                selection,
                remaining as i64,
                outcomes.len() as i64,
                cursor
            ],
        )?;
        for (ordinal, outcome) in outcomes.iter().enumerate() {
            tx.sql.execute(
                "INSERT INTO recovery_outcomes (recovery_id, idempotency_key, ordinal, lead_id, body) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    request.recovery_id,
                    request.idempotency_key,
                    ordinal as i64,
                    outcome.lead_id,
                    prost::Message::encode_to_vec(outcome)
                ],
            )?;
        }
        Ok(())
    };
    store().map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(outcomes)
}

#[doc(hidden)]
pub fn load_outcomes(
    conn: &rusqlite::Connection,
    recovery_id: &str,
    key: &str,
) -> Result<Vec<v1::RecoveryLeadOutcome>, crate::error::DaemonError> {
    let mut stmt = conn.prepare(
        "SELECT body FROM recovery_outcomes WHERE recovery_id = ?1 AND idempotency_key = ?2 ORDER BY ordinal",
    )?;
    let mut rows = stmt.query(params![recovery_id, key])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let body: Vec<u8> = row.get(0)?;
        out.push(<v1::RecoveryLeadOutcome as prost::Message>::decode(
            body.as_slice(),
        )?);
    }
    Ok(out)
}

#[doc(hidden)]
pub fn load_attempt_remaining(
    conn: &rusqlite::Connection,
    recovery_id: &str,
    key: &str,
) -> Result<Option<u64>, crate::error::DaemonError> {
    let remaining: Option<i64> = conn
        .query_row(
            "SELECT remaining_unresolved FROM recovery_attempts WHERE recovery_id = ?1 AND idempotency_key = ?2",
            params![recovery_id, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(remaining.map(|r| r as u64))
}
