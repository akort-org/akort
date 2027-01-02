//! The dispatched governance beside its open attempt, so that a later daemon process checks the turn as this one would.

use akort_proto::v1;
use serde::{Deserialize, Serialize};

use super::{DispatchedGovernance, is_strict_governance};
use crate::daemon::AkortDaemon;
use crate::routing::governance::{ChainEntry, EffectivePolicy};
use crate::session_store::{self as store, StoreError};
use crate::state::{ActiveAttempt, AttemptGovernance};
use crate::storage::Tx;
use crate::transcript::row_id;

/// Follows a restart whose turn may have lost output for good: whether any was held then is unknown.
pub(super) const OUTPUT_MAY_BE_MISSING: &str = "[akort restarted while this turn ran. Output from before the restart may be missing here.]\n\n";

const RECORD_LOST: &str = "akort restarted during this turn and lost the record of which model it was allowed to use, so output that could not be checked is not shown";

/// Also fits a turn of which a part was checked and written before the restart.
const GIVEN_UP: &str = "akort restarted during this turn, which was too long to be checked again after that, so its remaining output is not shown";

/// What one attempt's output and login are checked against.
#[derive(Debug, Clone)]
pub(super) enum TurnGovernance {
    Dispatched(Box<DispatchedGovernance>),
    /// A resumed attempt nothing can verify any more, and why: its output is held, and its end fails it unwritten.
    Lost(&'static str),
}

impl TurnGovernance {
    pub(super) fn is_strict(&self) -> bool {
        match self {
            Self::Dispatched(governance) => is_strict_governance(governance),
            Self::Lost(_) => true,
        }
    }

    pub(super) fn is_lost(&self) -> bool {
        matches!(self, Self::Lost(_))
    }
}

/// `v1::RouteTarget`, whose generated type has no serde form.
#[derive(Serialize, Deserialize)]
struct Route {
    environment_id: String,
    harness_key: String,
    model_key: String,
    pool_key: String,
    effort_key: Option<String>,
    execution_mode: Option<i32>,
}

/// The stored form of [`DispatchedGovernance`].
#[derive(Serialize, Deserialize)]
struct Admitted {
    require_owner_approval: bool,
    min_remaining_quota_pct: Option<u8>,
    policy_revision: u64,
    mission_id: String,
    agent_id: String,
    plan_node_id: Option<String>,
    role: String,
    route: Route,
    adapter_key: String,
    account_id: String,
    credential_epoch: Option<u64>,
    endpoint_fingerprint: Option<String>,
    /// `None` for the chain's standard entry.
    fallback_failover_eligible: Option<bool>,
}

impl DispatchedGovernance {
    /// Stores it beside `attempt`, in the transaction that admits the attempt.
    pub(crate) fn store_in_tx(
        &self,
        tx: &mut Tx,
        attempt: &ActiveAttempt,
    ) -> Result<(), StoreError> {
        // Without `..`, so that a new route field cannot be left out.
        let v1::RouteTarget {
            environment_id,
            harness_key,
            model_key,
            pool_key,
            effort_key,
            execution_mode,
        } = self.route.clone();
        let admitted = serde_json::to_string(&Admitted {
            require_owner_approval: self.policy.require_owner_approval,
            min_remaining_quota_pct: self.policy.min_remaining_quota_pct,
            policy_revision: self.policy.policy_revision,
            mission_id: self.mission_id.clone(),
            agent_id: self.agent_id.clone(),
            plan_node_id: self.plan_node_id.clone(),
            role: self.role.clone(),
            route: Route {
                environment_id,
                harness_key,
                model_key,
                pool_key,
                effort_key,
                execution_mode,
            },
            adapter_key: self.adapter_key.clone(),
            account_id: self.account_id.clone(),
            credential_epoch: self.credential_epoch,
            endpoint_fingerprint: self.endpoint_fingerprint.clone(),
            fallback_failover_eligible: match self.chain_entry {
                ChainEntry::Standard => None,
                ChainEntry::FallbackOnly { failover_eligible } => Some(failover_eligible),
            },
        })
        .map_err(|error| StoreError::Corrupt(format!("dispatched governance: {error}")))?;
        let meta = tx
            .internal()
            .agents
            .get_mut(&self.agent_id)
            .ok_or_else(|| StoreError::Corrupt(format!("agent {} has no meta", self.agent_id)))?;
        meta.attempt_governance = Some(AttemptGovernance {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
            admitted,
            output_released: false,
        });
        Ok(())
    }

    fn of_stored(admitted: &str) -> Result<Self, String> {
        let stored: Admitted = serde_json::from_str(admitted).map_err(|error| error.to_string())?;
        Ok(Self {
            policy: EffectivePolicy {
                require_owner_approval: stored.require_owner_approval,
                min_remaining_quota_pct: stored.min_remaining_quota_pct,
                policy_revision: stored.policy_revision,
            },
            mission_id: stored.mission_id,
            agent_id: stored.agent_id,
            plan_node_id: stored.plan_node_id,
            role: stored.role,
            route: v1::RouteTarget {
                environment_id: stored.route.environment_id,
                harness_key: stored.route.harness_key,
                model_key: stored.route.model_key,
                pool_key: stored.route.pool_key,
                effort_key: stored.route.effort_key,
                execution_mode: stored.route.execution_mode,
            },
            adapter_key: stored.adapter_key,
            account_id: stored.account_id,
            credential_epoch: stored.credential_epoch,
            endpoint_fingerprint: stored.endpoint_fingerprint,
            chain_entry: match stored.fallback_failover_eligible {
                None => ChainEntry::Standard,
                Some(failover_eligible) => ChainEntry::FallbackOnly { failover_eligible },
            },
        })
    }
}

/// What an earlier daemon process left of an attempt that is still open.
pub(super) struct Earlier {
    pub(super) governance: TurnGovernance,
    /// Rows already in the transcript; with them a turn that fails without another word counts as cut off, not as unanswered.
    pub(super) rows: u64,
    /// Their text; read only for a strict turn, which is replayed from its start.
    pub(super) text: String,
    /// The runtime was let to forget output that was unwritten; such a strict turn is [`TurnGovernance::Lost`].
    pub(super) output_released: bool,
}

/// Reads what is stored of `attempt`; a missing or unreadable record is logged and makes the turn unverifiable.
pub(super) async fn earlier(
    daemon: &AkortDaemon,
    agent_id: &str,
    attempt: &ActiveAttempt,
) -> Result<Earlier, StoreError> {
    let (agent, open) = (agent_id.to_owned(), attempt.clone());
    store::write(daemon, move |tx| {
        let stored = tx
            .internal_ref()
            .agents
            .get(&agent)
            .and_then(|meta| meta.attempt_governance.as_ref())
            .filter(|stored| stored.names(&open));
        let output_released = stored.is_some_and(|stored| stored.output_released);
        let read = stored
            .ok_or_else(|| "nothing is stored for this attempt".to_owned())
            .and_then(|stored| DispatchedGovernance::of_stored(&stored.admitted));
        let governance = match read {
            // What it said before is gone, and with it the models it reported then.
            Ok(governance) if output_released && is_strict_governance(&governance) => {
                tracing::error!(
                    code = "resumed_turn_output_given_up",
                    agent_id = %agent,
                    intent_key = %open.intent_key,
                    "a resumed turn is not replayed from its start, so it cannot be verified; its output is held and the turn will fail"
                );
                TurnGovernance::Lost(GIVEN_UP)
            }
            Ok(governance) => TurnGovernance::Dispatched(Box::new(governance)),
            Err(reason) => {
                tracing::error!(
                    code = "resumed_turn_governance_lost",
                    agent_id = %agent,
                    intent_key = %open.intent_key,
                    %reason,
                    "a resumed turn cannot be verified; its output is held and the turn will fail unwritten"
                );
                TurnGovernance::Lost(RECORD_LOST)
            }
        };
        let rows = tx.transcripts().max_persisted_row(&open.intent_key)?;
        let text = match governance.is_strict() {
            true => written_in_tx(tx, &open.intent_key, rows)?,
            false => String::new(),
        };
        Ok(Earlier {
            governance,
            rows,
            text,
            output_released,
        })
    })
    .await
}

fn written_in_tx(tx: &Tx, intent_key: &str, rows: u64) -> Result<String, StoreError> {
    let mut text = String::new();
    for row in 1..=rows {
        let item = tx.transcripts().get(&row_id(intent_key, row))?;
        if let Some(v1::transcript_item::Body::Text(segment)) = item.and_then(|item| item.body) {
            text.push_str(&segment.text);
        }
    }
    Ok(text)
}

/// `text` without what is already written of it; text that differs from the written one is kept whole and ends the match.
pub(super) fn unwritten(replayed: &mut String, mut text: String) -> Option<String> {
    if replayed.starts_with(text.as_str()) {
        replayed.drain(..text.len());
        return None;
    }
    if text.starts_with(replayed.as_str()) {
        text.drain(..replayed.len());
    } else {
        tracing::error!(
            code = "replayed_output_differs",
            expected_bytes = replayed.len(),
            "a resumed turn did not repeat the text already written; its output may appear twice"
        );
    }
    replayed.clear();
    Some(text)
}
