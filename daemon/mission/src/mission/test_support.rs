use akort_proto::v1;

use super::RestartRotation;
use crate::error::Rejection;
use crate::storage::{Decision, Tx};

#[doc(hidden)]
pub const ENVELOPE_ORIGIN: &str = super::ENVELOPE_ORIGIN;

#[doc(hidden)]
pub fn envelope<T: serde::de::DeserializeOwned>(payload: &[u8], field: &str) -> Option<T> {
    super::envelope(payload, field)
}

#[doc(hidden)]
pub fn restart_in_tx(
    tx: &mut Tx,
    agent_id: String,
    policy: v1::ContextPolicy,
    rotation: Option<RestartRotation>,
    meta: Option<&v1::CommandMeta>,
) -> Decision {
    super::restart_in_tx(
        tx,
        agent_id,
        policy,
        rotation,
        meta,
        super::completion::Cause::Message,
    )
}

#[doc(hidden)]
pub fn try_pin_migrated_route(
    tx: &mut Tx<'_>,
    agent_id: &str,
    preferred_provider: Option<&str>,
    preferred_model: Option<&str>,
) -> bool {
    super::pin_best_route(tx, agent_id, preferred_provider, preferred_model)
        .expect("the ledger is readable")
}

#[doc(hidden)]
pub fn bind_evidence(
    tx: &Tx,
    check: &v1::StageCheck,
    stage: &v1::Stage,
    evidence: &v1::Ref,
) -> Result<(), Rejection> {
    super::control::bind_evidence(tx, check, stage, evidence)
}

/// Checks every queue after every transaction this process commits from now on; see `queue_invariant`.
#[doc(hidden)]
pub fn check_queues_on_commit() {
    super::queue_invariant::install();
}
