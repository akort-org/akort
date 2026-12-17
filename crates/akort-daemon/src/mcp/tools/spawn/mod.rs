// SPDX-License-Identifier: AGPL-3.0-only
//! F184 spawn admission: maps the governance gate onto the existing `Rejection`/`IssueCode` types for the MCP surface.

use std::collections::BTreeSet;

use akort_proto::v1::{self, IssueCode};
use serde_json::{Map, Value};

use crate::error::{Rejection, invalid, issue};
use crate::routing::governance::{self, GovernanceError, RejectReason, SpawnBypass};
use crate::state::DaemonState;

/// Pools a spawn may name via `route_ref`: agents get none when a role/mission chain is configured,
/// else only their parent's pinned pool; owner/device callers get every pool.
pub(crate) fn advertised_pools_for_spawn(
    state: &DaemonState,
    is_agent: bool,
    mission_id: &str,
    role_key: &str,
    parent_id: &str,
) -> BTreeSet<String> {
    if !is_agent {
        return state.tables.pools.keys().cloned().collect();
    }
    use v1::fallback_policy::Scope;
    let chain_configured = state.tables.policies.values().any(|policy| {
        policy.scope.as_ref().is_some_and(|scope| match scope {
            Scope::MissionId(id) => !mission_id.is_empty() && id == mission_id,
            Scope::RoleKey(key) => !role_key.is_empty() && key == role_key,
            _ => false,
        })
    });
    if chain_configured {
        return BTreeSet::new();
    }
    state
        .get::<v1::Pin>(parent_id)
        .and_then(|pin| pin.route.as_ref())
        .map(|route| route.pool_key.clone())
        .filter(|pool| !pool.is_empty())
        .into_iter()
        .collect()
}

/// Raw-args guard before decode: override keys at any depth and any `route_ref` shape not exactly understood.
pub(crate) fn admit_spawn_args(
    args: &Map<String, Value>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), Rejection> {
    governance::check_spawn_args(args, advertised_pools).map_err(bypass_rejection)
}

/// Typed guard after `opt_ref` decodes `route_ref`, so positional and other wire forms are authorized too.
pub(crate) fn admit_route_ref(
    route_ref: Option<&v1::Ref>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), Rejection> {
    governance::authorize_route_ref(route_ref, advertised_pools).map_err(bypass_rejection)
}

pub(crate) fn bypass_rejection(bypass: SpawnBypass) -> Rejection {
    match bypass {
        SpawnBypass::OverrideKey(_) | SpawnBypass::UnsupportedRouteRef => invalid(),
        SpawnBypass::UnadvertisedPool(_) => issue(IssueCode::PermissionDenied),
    }
}

pub(crate) fn reject_reason_rejection(reason: RejectReason) -> Rejection {
    match reason {
        RejectReason::HardCap | RejectReason::AccountIneligible => issue(IssueCode::GateBlocked),
        RejectReason::FallbackOnly => issue(IssueCode::PermissionDenied),
        RejectReason::EndpointChanged => issue(IssueCode::RevisionConflict),
        RejectReason::AccountNotRegistered => issue(IssueCode::NotFound),
    }
}

pub(crate) fn governance_rejection(error: GovernanceError) -> Rejection {
    match error {
        GovernanceError::InvalidTuple(_) => invalid(),
        GovernanceError::Stale => issue(IssueCode::RevisionConflict),
        GovernanceError::ExecutedModelMismatch(_) => issue(IssueCode::ProviderFailure),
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
    fn the_typed_guard_authorizes_what_the_real_decoder_produces() {
        let advertised = BTreeSet::from(["pool-a".to_owned()]);
        for (raw, expected) in [
            (
                json!(["pools", "pool-b"]),
                Some(IssueCode::PermissionDenied),
            ),
            (
                json!(["agents", "pool-a"]),
                Some(IssueCode::InvalidArgument),
            ),
            (json!({ "id": "pool-a" }), Some(IssueCode::InvalidArgument)),
            (json!(["pool", "pool-a"]), None),
        ] {
            let args = json!({ "route_ref": raw.clone() })
                .as_object()
                .cloned()
                .unwrap_or_default();
            let decoded = super::super::opt_ref(&args, "route_ref").expect("decodes");
            assert_eq!(
                admit_route_ref(decoded.as_ref(), &advertised)
                    .map_err(code)
                    .err(),
                expected.map(Some),
                "{raw}"
            );
            assert!(
                admit_spawn_args(&args, &advertised).is_err() || expected.is_none(),
                "raw guard {raw}"
            );
        }
    }

    #[test]
    fn nested_or_aliased_route_ref_keys_are_rejected() {
        let advertised = BTreeSet::from(["pool-a".to_owned()]);
        for raw in [
            json!({ "routeRef": { "kind": "pool", "id": "pool-a" } }),
            json!({ "instances": [{ "route_ref": { "kind": "pool", "id": "pool-a" } }] }),
            json!({ "stages": [{ "checks": [{ "routeRef": { "kind": "pool", "id": "pool-a" } }] }] }),
        ] {
            let args = raw.as_object().cloned().unwrap_or_default();
            assert_eq!(
                admit_spawn_args(&args, &advertised).map_err(code),
                Err(Some(IssueCode::InvalidArgument)),
                "{raw}"
            );
        }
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

    #[test]
    fn a_strict_executed_model_mismatch_maps_to_a_provider_failure() {
        let mismatch = governance::ExecutedModelMismatch {
            role: "reviewer".into(),
            authorized_model: "a".into(),
            executed_model: "b".into(),
            reasoning_effort: governance::NO_REASONING_EFFORT.into(),
            route_spec: "[]".into(),
            account_id: "acct".into(),
        };
        assert_eq!(
            code(governance_rejection(
                GovernanceError::ExecutedModelMismatch(Box::new(mismatch))
            )),
            Some(IssueCode::ProviderFailure)
        );
    }
}
