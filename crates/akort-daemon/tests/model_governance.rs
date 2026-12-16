// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4B §1: strict model and quota governance over the 0012 approval tables.

use std::collections::BTreeSet;

use akort_daemon::routing::governance::{
    self, ApprovalChoice, ApprovalScope, ApprovalTuple, DispatchKind, GovernanceDecision,
    GovernanceError, GovernanceInput, NO_REASONING_EFFORT, RejectReason, SpawnBypass,
};
use akort_daemon::storage::migrate_through;
use akort_proto::v1;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

const SCARCE: &str = "gpt-6.3-astra";
const ACCOUNT: &str = "acct-codex-1";
const OTHER_ACCOUNT: &str = "acct-codex-2";
const NOW: i64 = 1_800_000_000_000;

fn db() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, i64::MAX).expect("migrate");
    for (account, provider_account) in [(ACCOUNT, "user-1"), (OTHER_ACCOUNT, "user-2")] {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
               refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', ?2, 'local', 0, 'local_harness', ?3, ?4, ?4)",
            params![account, provider_account, format!("/state/accounts/codex/{account}"), NOW],
        )
        .expect("seed account");
    }
    conn
}

fn bump_generation(conn: &Connection, account: &str) {
    conn.execute(
        "UPDATE account_sources SET generation = generation + 1, home_path = home_path || '-rotated'
         WHERE account_id = ?1",
        params![account],
    )
    .expect("bump generation");
}

fn route(model: &str, effort: Option<&str>) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: "env-local".into(),
        harness_key: "codex".into(),
        model_key: model.into(),
        pool_key: "pool-codex".into(),
        effort_key: effort.map(str::to_owned),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

fn input<'a>(
    kind: DispatchKind,
    route: &'a v1::RouteTarget,
    account: &'a str,
) -> GovernanceInput<'a> {
    GovernanceInput {
        kind,
        role: "implementer",
        route,
        adapter_key: "codex",
        dispatch_account_key: account,
        remaining_quota_pct: Some(80),
        fallback_only: false,
        standard_primary_model: Some("gpt-6.2"),
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().expect("object").clone()
}

fn needs(decision: GovernanceDecision) -> (String, ApprovalTuple) {
    match decision {
        GovernanceDecision::NeedsOwnerApproval {
            approval_id, tuple, ..
        } => (approval_id, tuple),
        other => panic!("expected NeedsOwnerApproval, got {other:?}"),
    }
}

/// Evaluates, approves the pending binding as the owner, and returns its id.
fn approve(conn: &Connection, input: &GovernanceInput<'_>) -> String {
    let (approval_id, _) = needs(governance::evaluate(conn, input, NOW).expect("evaluate"));
    governance::decide_approval(conn, &approval_id, true, "owner", NOW).expect("approve");
    approval_id
}

#[test]
fn direct_model_provider_and_effort_overrides_are_blocked() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    for key in [
        "model",
        "provider",
        "effort",
        "model_key",
        "effort_key",
        "reasoning_effort",
        "provider_key",
    ] {
        let err =
            governance::check_spawn_args(&args(json!({ key: "x", "task": "t" })), &advertised)
                .expect_err("override is blocked");
        assert_eq!(err, SpawnBypass::OverrideKey(key.to_owned()), "{key}");
    }
    let nested = governance::check_spawn_args(
        &args(json!({ "route_ref": { "kind": "pool", "id": "pool-codex", "model_key": SCARCE } })),
        &advertised,
    );
    assert_eq!(nested, Err(SpawnBypass::OverrideKey("model_key".into())));
    assert_eq!(
        governance::check_spawn_args(&args(json!({ "task": "t" })), &advertised),
        Ok(())
    );
}

#[test]
fn unadvertised_route_ref_pool_bypass_is_blocked() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    for kind in ["pool", "pools"] {
        let err = governance::check_spawn_args(
            &args(json!({ "route_ref": { "kind": kind, "id": "pool-astra-scarce" } })),
            &advertised,
        )
        .expect_err("unadvertised pool");
        assert_eq!(
            err,
            SpawnBypass::UnadvertisedPool("pool-astra-scarce".into())
        );
        assert_eq!(
            governance::check_spawn_args(
                &args(json!({ "route_ref": { "kind": kind, "id": "pool-codex" } })),
                &advertised,
            ),
            Ok(()),
            "{kind}"
        );
    }
}

#[test]
fn scarce_model_needs_owner_approval_bound_to_the_exact_tuple() {
    let conn = db();
    let route = route(SCARCE, Some("high"));
    let decision = governance::evaluate(
        &conn,
        &input(DispatchKind::FreshLaunch, &route, ACCOUNT),
        NOW,
    )
    .expect("evaluate");
    let GovernanceDecision::NeedsOwnerApproval {
        approval_id,
        tuple,
        choices,
        scope,
    } = decision
    else {
        panic!("scarce model must wait for the owner: {decision:?}");
    };
    assert_eq!(tuple.selected_model(), SCARCE);
    assert_eq!(tuple.reasoning_effort(), "high");
    assert_eq!(tuple.account_id(), ACCOUNT);
    assert_eq!(tuple.account_generation(), 1);
    assert_eq!(tuple.policy_revision(), governance::DEFAULT_POLICY_REVISION);
    assert!(tuple.route_spec().contains("pool-codex"));
    assert_eq!(scope, ApprovalScope::Once);
    assert_eq!(
        choices,
        vec![
            ApprovalChoice::AllowThis {
                model: SCARCE.into(),
                effort: "high".into()
            },
            ApprovalChoice::UseStandard {
                role: "implementer".into(),
                primary_model: "gpt-6.2".into()
            },
        ]
    );
    let stored: (String, String, String, String, String, i64, i64, String) = conn
        .query_row(
            "SELECT role, route_spec, selected_model, reasoning_effort, account_id, account_generation,
                    policy_revision, state FROM model_approval_bindings WHERE approval_id = ?1",
            params![approval_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .expect("pending binding");
    assert_eq!(
        stored,
        (
            "implementer".into(),
            tuple.route_spec().to_owned(),
            SCARCE.into(),
            "high".into(),
            ACCOUNT.into(),
            1,
            governance::DEFAULT_POLICY_REVISION as i64,
            "pending".into(),
        )
    );
    let again = needs(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &route, ACCOUNT),
            NOW,
        )
        .expect("re-evaluate"),
    );
    assert_eq!(again.0, approval_id, "a pending request is not duplicated");

    governance::decide_approval(&conn, &approval_id, true, "owner", NOW).expect("approve");
    let other_effort = route_with_effort(SCARCE, "low");
    assert!(matches!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &other_effort, ACCOUNT),
            NOW
        )
        .expect("evaluate"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
    assert_eq!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &route, ACCOUNT),
            NOW
        )
        .expect("evaluate"),
        GovernanceDecision::Admit {
            approval_id: Some(approval_id)
        }
    );
}

fn route_with_effort(model: &str, effort: &str) -> v1::RouteTarget {
    route(model, Some(effort))
}

#[test]
fn ordinary_models_admit_without_approval() {
    let conn = db();
    let route = route("gpt-6.2", None);
    assert_eq!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &route, ACCOUNT),
            NOW
        )
        .expect("evaluate"),
        GovernanceDecision::Admit { approval_id: None }
    );
}

#[test]
fn policy_revision_bump_invalidates_a_prior_approval() {
    let conn = db();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let approval_id = approve(&conn, &launch);
    governance::put_policy(&conn, "implementer", SCARCE, true, None, NOW).expect("policy");
    let (fresh, tuple) = needs(governance::evaluate(&conn, &launch, NOW).expect("evaluate"));
    assert_ne!(fresh, approval_id);
    assert!(tuple.policy_revision() > governance::DEFAULT_POLICY_REVISION);
    assert!(
        governance::recheck_before_dispatch(&conn, &launch, Some(&approval_id), NOW).is_err(),
        "a stale approval never dispatches"
    );
}

#[test]
fn account_generation_bump_invalidates_a_prior_approval() {
    let conn = db();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let approval_id = approve(&conn, &launch);
    bump_generation(&conn, ACCOUNT);
    let (fresh, tuple) = needs(governance::evaluate(&conn, &launch, NOW).expect("evaluate"));
    assert_ne!(fresh, approval_id);
    assert_eq!(tuple.account_generation(), 2);
    assert!(governance::recheck_before_dispatch(&conn, &launch, Some(&approval_id), NOW).is_err());
}

#[test]
fn f196_absent_empty_and_none_reasoning_effort_canonicalize_together() {
    let absent = route(SCARCE, None);
    let empty = route(SCARCE, Some(""));
    let blank = route(SCARCE, Some("  "));
    let tuples: Vec<ApprovalTuple> = [&absent, &empty, &blank]
        .into_iter()
        .map(|r| ApprovalTuple::new(r, "codex", ACCOUNT, 1, 1).expect("tuple"))
        .collect();
    assert!(tuples.iter().all(|t| t == &tuples[0]));
    assert_eq!(tuples[0].reasoning_effort(), NO_REASONING_EFFORT);
    assert_eq!(governance::canonical_effort(None), NO_REASONING_EFFORT);
    assert_eq!(governance::canonical_effort(Some("")), NO_REASONING_EFFORT);

    let conn = db();
    let approval_id = approve(&conn, &input(DispatchKind::FreshLaunch, &absent, ACCOUNT));
    assert_eq!(
        governance::evaluate(&conn, &input(DispatchKind::Retry, &empty, ACCOUNT), NOW)
            .expect("evaluate"),
        GovernanceDecision::Admit {
            approval_id: Some(approval_id)
        },
        "an approval for an absent effort covers the empty effort"
    );
}

#[test]
fn local_v1_tuples_bind_the_dispatched_account_key_not_the_pool_alias() {
    let mut local = route("qwen4-35b-a3b", None);
    local.harness_key = "studio-alias".into();
    local.pool_key = "pool-alias".into();
    let tuple = ApprovalTuple::new(&local, governance::LOCAL_V1_ADAPTER, "acct-vllm-7", 1, 1)
        .expect("tuple");
    assert_eq!(tuple.account_id(), "acct-vllm-7");
    assert!(tuple.route_spec().contains("acct-vllm-7"));
    assert!(!tuple.route_spec().contains("pool-alias"));
    let mut renamed = local.clone();
    renamed.pool_key = "another-alias".into();
    let same = ApprovalTuple::new(&renamed, governance::LOCAL_V1_ADAPTER, "acct-vllm-7", 1, 1)
        .expect("tuple");
    assert_eq!(tuple, same);
}

#[test]
fn f190_the_resolved_account_is_rechecked_on_every_new_pin() {
    let conn = db();
    let route = route(SCARCE, Some("high"));
    let approval_id = approve(&conn, &input(DispatchKind::FreshLaunch, &route, ACCOUNT));
    for kind in [DispatchKind::Failover, DispatchKind::SetAgentRoute] {
        let (fresh, tuple) = needs(
            governance::evaluate(&conn, &input(kind, &route, OTHER_ACCOUNT), NOW)
                .expect("evaluate"),
        );
        assert_ne!(fresh, approval_id, "{kind:?}");
        assert_eq!(tuple.account_id(), OTHER_ACCOUNT);
    }
    assert!(
        governance::recheck_before_dispatch(
            &conn,
            &input(DispatchKind::Failover, &route, OTHER_ACCOUNT),
            Some(&approval_id),
            NOW
        )
        .is_err(),
        "an approval never carries to another account"
    );
    bump_generation(&conn, ACCOUNT);
    assert!(matches!(
        governance::evaluate(&conn, &input(DispatchKind::Retry, &route, ACCOUNT), NOW)
            .expect("evaluate"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
}

#[test]
fn quota_floor_holds_the_spawn_in_owner_approval() {
    let conn = db();
    governance::put_policy(&conn, "implementer", "gpt-6.2", false, Some(25), NOW).expect("policy");
    let route = route("gpt-6.2", Some("medium"));
    let mut low = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    low.remaining_quota_pct = Some(10);
    let (approval_id, _) = needs(governance::evaluate(&conn, &low, NOW).expect("evaluate"));
    let mut unknown = low.clone();
    unknown.remaining_quota_pct = None;
    assert!(
        matches!(
            governance::evaluate(&conn, &unknown, NOW).expect("evaluate"),
            GovernanceDecision::NeedsOwnerApproval { .. }
        ),
        "an unknown remaining quota fails closed"
    );
    let mut healthy = low.clone();
    healthy.remaining_quota_pct = Some(60);
    assert_eq!(
        governance::evaluate(&conn, &healthy, NOW).expect("evaluate"),
        GovernanceDecision::Admit { approval_id: None }
    );
    let mut exhausted = low.clone();
    exhausted.remaining_quota_pct = Some(0);
    assert_eq!(
        governance::evaluate(&conn, &exhausted, NOW).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::HardCap)
    );
    governance::decide_approval(&conn, &approval_id, false, "owner", NOW).expect("deny");
    assert_eq!(
        governance::evaluate(&conn, &low, NOW).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::ApprovalDenied)
    );
}

#[test]
fn fallback_only_routes_admit_only_on_failover() {
    let conn = db();
    let route = route("gpt-6.2", None);
    let mut fresh = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    fresh.fallback_only = true;
    assert_eq!(
        governance::evaluate(&conn, &fresh, NOW).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::FallbackOnly)
    );
    let mut failover = fresh.clone();
    failover.kind = DispatchKind::Failover;
    assert_eq!(
        governance::evaluate(&conn, &failover, NOW).expect("evaluate"),
        GovernanceDecision::Admit { approval_id: None }
    );
}

#[test]
fn recheck_before_dispatch_consumes_the_approval_exactly_once() {
    let conn = db();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let approval_id = approve(&conn, &launch);
    governance::recheck_before_dispatch(&conn, &launch, Some(&approval_id), NOW)
        .expect("first dispatch");
    let state: String = conn
        .query_row(
            "SELECT state FROM model_approval_bindings WHERE approval_id = ?1",
            params![approval_id],
            |r| r.get(0),
        )
        .expect("state");
    assert_eq!(state, "used");
    assert!(matches!(
        governance::recheck_before_dispatch(&conn, &launch, Some(&approval_id), NOW),
        Err(GovernanceError::Stale)
    ));
    assert!(matches!(
        governance::evaluate(&conn, &launch, NOW).expect("evaluate"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
    assert!(
        governance::recheck_before_dispatch(&conn, &launch, None, NOW).is_err(),
        "an approval-gated route never dispatches without one"
    );
}

#[test]
fn executed_model_mismatch_fails_strict_roles_and_reports_the_payload() {
    let route = route(SCARCE, Some("high"));
    let tuple = ApprovalTuple::new(&route, "codex", ACCOUNT, 1, 1).expect("tuple");
    let mut reviewer = input(DispatchKind::WarmReviewer, &route, ACCOUNT);
    reviewer.role = "reviewer";
    assert_eq!(
        governance::verify_executed_model(&reviewer, SCARCE, true),
        Ok(None)
    );
    let err = governance::verify_executed_model(&reviewer, "gpt-5-mini", true)
        .expect_err("strict roles fail closed");
    assert_eq!(err.role, "reviewer");
    assert_eq!(err.authorized_model, SCARCE);
    assert_eq!(err.executed_model, "gpt-5-mini");
    assert_eq!(err.route_spec, tuple.route_spec());
    assert_eq!(err.account_id, ACCOUNT);
    assert_eq!(err.reasoning_effort, "high");
    let implementer = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let surfaced = governance::verify_executed_model(&implementer, "gpt-5-mini", false)
        .expect("non-strict roles proceed");
    assert_eq!(
        surfaced.map(|m| m.executed_model),
        Some("gpt-5-mini".into())
    );
    assert!(
        governance::verify_executed_model(&reviewer, "", true).is_err(),
        "an unreported executed model fails closed"
    );
}

#[test]
fn one_gate_covers_every_dispatch_kind() {
    for kind in DispatchKind::ALL {
        let conn = db();
        let route = route(SCARCE, Some("high"));
        let gated = input(kind, &route, ACCOUNT);
        let approval_id = approve(&conn, &gated);
        assert_eq!(
            governance::evaluate(&conn, &gated, NOW).expect("evaluate"),
            GovernanceDecision::Admit {
                approval_id: Some(approval_id.clone())
            },
            "{kind:?}"
        );
        governance::recheck_before_dispatch(&conn, &gated, Some(&approval_id), NOW)
            .unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        assert!(
            governance::recheck_before_dispatch(&conn, &gated, Some(&approval_id), NOW).is_err(),
            "{kind:?} reuses a consumed approval"
        );
    }
    assert!(DispatchKind::ALL.contains(&DispatchKind::WarmReuse));
    assert!(DispatchKind::ALL.contains(&DispatchKind::WarmReviewer));
    assert!(DispatchKind::ALL.contains(&DispatchKind::Retry));
    assert!(DispatchKind::ALL.contains(&DispatchKind::Failover));
}
