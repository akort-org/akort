// SPDX-License-Identifier: AGPL-3.0-only
//! F184 spawn admission: maps the governance gate onto the existing `Rejection`/`IssueCode` types for the MCP surface.
#![allow(
    dead_code,
    reason = "wired into actions.rs and scheduler.rs by w4be-integrate"
)]

use std::collections::BTreeSet;

use akort_proto::v1::IssueCode;
use serde_json::{Map, Value};

use crate::error::{Rejection, invalid, issue};
use crate::routing::governance::{self, GovernanceError, RejectReason, SpawnBypass};

/// Refuses agent-supplied model/provider/effort overrides and unadvertised `route_ref` pools.
pub(crate) fn admit_spawn_args(
    args: &Map<String, Value>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), Rejection> {
    governance::check_spawn_args(args, advertised_pools).map_err(bypass_rejection)
}

pub(crate) fn bypass_rejection(bypass: SpawnBypass) -> Rejection {
    match bypass {
        SpawnBypass::OverrideKey(_) => invalid(),
        SpawnBypass::UnadvertisedPool(_) => issue(IssueCode::PermissionDenied),
    }
}

pub(crate) fn reject_reason_rejection(reason: RejectReason) -> Rejection {
    match reason {
        RejectReason::HardCap => issue(IssueCode::GateBlocked),
        RejectReason::FallbackOnly | RejectReason::ApprovalDenied => {
            issue(IssueCode::PermissionDenied)
        }
        RejectReason::AccountNotRegistered => issue(IssueCode::NotFound),
    }
}

pub(crate) fn governance_rejection(error: GovernanceError) -> Rejection {
    match error {
        GovernanceError::InvalidTuple(_) => invalid(),
        GovernanceError::Stale => issue(IssueCode::RevisionConflict),
        GovernanceError::Rejected(reason) => reject_reason_rejection(reason),
        GovernanceError::Db(error) => {
            tracing::error!(%error, "model governance read failed");
            issue(IssueCode::Unsupported)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn code(rejection: Rejection) -> Option<IssueCode> {
        rejection.code()
    }

    #[test]
    fn overrides_are_invalid_and_unadvertised_pools_are_denied() {
        let advertised = BTreeSet::from(["pool-a".to_owned()]);
        let model = json!({ "model": "x" })
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            admit_spawn_args(&model, &advertised).map_err(code),
            Err(Some(IssueCode::InvalidArgument))
        );
        let pool = json!({ "route_ref": { "kind": "pools", "id": "pool-b" } })
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            admit_spawn_args(&pool, &advertised).map_err(code),
            Err(Some(IssueCode::PermissionDenied))
        );
        let ok = json!({ "route_ref": { "kind": "pool", "id": "pool-a" } })
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert_eq!(admit_spawn_args(&ok, &advertised).map_err(code), Ok(()));
    }

    #[test]
    fn stale_approvals_map_to_a_revision_conflict() {
        assert_eq!(
            code(governance_rejection(GovernanceError::Stale)),
            Some(IssueCode::RevisionConflict)
        );
        assert_eq!(
            code(governance_rejection(GovernanceError::Rejected(
                RejectReason::HardCap
            ))),
            Some(IssueCode::GateBlocked)
        );
    }
}
