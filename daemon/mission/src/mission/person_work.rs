//! Tracks when a person starts work in a mission and fences stop commands against newer person work.

use akort_proto::v1;

use super::control::{Caller, caller};
use crate::error::{Rejection, revision_conflict};
use crate::ledger::{bump, revision};
use crate::storage::Tx;

/// Whether the command comes from a delegated agent; the Owner and paired devices are never agents.
pub(super) fn from_agent(tx: &Tx) -> bool {
    matches!(caller(tx), Caller::Agent { .. })
}

/// Records that a person started work in `mission_id`; answers the mission's new revision, or `None` when nothing was
/// recorded. A command whose receipt carries the mission must report that revision, or the next Stop armed with it
/// conflicts. Maintenance, schedules and workers write without a `request_id` and never stamp.
pub fn stamp(tx: &mut Tx, mission_id: &str) -> Result<Option<u64>, Rejection> {
    if tx.request_id.is_none() || from_agent(tx) {
        return Ok(None);
    }
    let Some(mut mission) = tx.get::<v1::Mission>(mission_id).cloned() else {
        tracing::warn!(code = "person_work_unrecorded", %mission_id, "a person's work names a mission that does not exist");
        return Ok(None);
    };
    let stamped = bump(&mut mission.r#ref);
    tx.put(mission);
    tx.internal()
        .missions
        .entry(mission_id.to_owned())
        .or_default()
        .work_revision = stamped;
    Ok(Some(stamped))
}

/// Refuses a stop whose `expected_revision` is older than the last person's work; `0` or no `meta` is no check.
pub fn fence_stop(
    tx: &Tx,
    mission_id: &str,
    meta: &Option<v1::CommandMeta>,
) -> Result<(), Rejection> {
    let expected = meta.as_ref().map_or(0, |meta| meta.expected_revision);
    let worked = tx
        .internal_ref()
        .missions
        .get(mission_id)
        .map_or(0, |meta| meta.work_revision);
    if expected == 0 || worked <= expected {
        return Ok(());
    }
    let current = tx
        .get::<v1::Mission>(mission_id)
        .map_or(worked, |mission| revision(&mission.r#ref));
    Err(revision_conflict(current))
}

#[cfg(test)]
mod tests;
